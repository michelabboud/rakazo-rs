//! ACC-23 account tools: feedback and preferences
//! through the executor (the approval-rule cases land
//! with the tool), plus offering gates.

use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;

use serde_json::{Value, json};
use sqlx::PgPool;

use rakazo_adapters::tools_executor::approval_pause_from_result;
use rakazo_adapters::types::AbortSignal;
use rakazo_contracts::integrations::{ActionApprovalEffect, ActionApprovalMatchKind};
use rakazo_db::approval_settings::{
    AutoReviewPreference, AutoReviewUpdate, MemberScope, save_preference,
};
use rakazo_worker::run_tools::context::{
    RunLease, RunScope, RunSource, RunToolContext, RunToolScope, ToolDeps,
};
use rakazo_worker::run_tools::execute::{
    RunToolExecutor, build_pg_executor_plain as build_pg_executor,
};
use rakazo_worker::run_tools::gate::decide::{CardPending, PersonGate, PersonGateState};
use rakazo_worker::run_tools::occurrence::Occurrences;
use rakazo_worker::run_tools::register_areas;
use rakazo_worker::run_tools::registry::ToolSpec;
use rakazo_worker::run_tools::registry::{Registry, ToolRegistrar};
use rakazo_worker::run_tools::reply::{Finish, ToolCall};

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
    sqlx::query(
        r#"INSERT INTO "organization" (id, slug, name, "createdAt") VALUES ($1, $1, $1, now())"#,
    )
    .bind(&fx.org)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(r#"INSERT INTO "user" (id, email, name, "createdAt", "updatedAt") VALUES ($1, $2, $1, now(), now())"#)
        .bind(&fx.user).bind(format!("{}@example.test", fx.user)).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO spaces (id, "organizationId", name) VALUES ($1, $2, 'S')"#)
        .bind(&fx.space)
        .bind(&fx.org)
        .execute(pool)
        .await
        .unwrap();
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
        payment_wallet_connected: false,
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
        email_inbox: false, email_send: false, email_claim: false,
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Never,
    Ask,
    Auto,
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
    make_executor_mode(pool, fx, trigger, source, fence, Mode::Never).await
}

async fn make_executor_mode(
    pool: &PgPool,
    fx: &Fx,
    trigger: &str,
    source: RunSource,
    fence: i32,
    mode: Mode,
) -> (Arc<RunToolExecutor>, Arc<RunToolContext>) {
    if mode != Mode::Ask {
        let mut tx = pool.begin().await.unwrap();
        let update = match mode {
            Mode::Never => AutoReviewUpdate {
                enabled: None,
                skip_approvals: Some(true),
            },
            Mode::Auto => AutoReviewUpdate {
                enabled: Some(true),
                skip_approvals: Some(false),
            },
            Mode::Ask => unreachable!(),
        };
        save_preference(
            &mut tx,
            &MemberScope {
                user_id: &fx.user,
                space_id: &fx.space,
            },
            update,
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
        let (executor, _ctx) = make_executor(&pool, &fx, "user", RunSource::OwnerStarted, 7).await;
        for _ in 0..5 {
            let outcome = executor
                .execute(call(
                    "feedback",
                    json!({ "kind": "feedback", "description": "More" }),
                ))
                .await
                .unwrap();
            assert_eq!(outcome.value["sent"], json!(true), "{}", outcome.value);
        }
        let outcome = executor
            .execute(call(
                "feedback",
                json!({ "kind": "feedback", "description": "More" }),
            ))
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
            .execute(call(
                "feedback",
                json!({ "kind": "bug", "description": "Broken" }),
            ))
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
        let (executor, _ctx) = make_executor(&pool, &fx, "user", RunSource::OwnerStarted, 99).await;
        let result = executor
            .execute(call(
                "feedback",
                json!({ "kind": "bug", "description": "Broken" }),
            ))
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
        let (executor, _ctx) = make_executor(&pool, &fx, "user", RunSource::OwnerStarted, 7).await;
        let outcome = executor
            .execute(call("update_preferences", json!({})))
            .await
            .unwrap();
        assert_eq!(outcome.value["timezone"], Value::Null);
        assert_eq!(outcome.value["marketingEmails"], json!(true));
        assert_eq!(outcome.value["composerModelPicker"], Value::Null);
        assert_eq!(outcome.value["streamReplies"], Value::Null);

        let outcome = executor
            .execute(call(
                "update_preferences",
                json!({ "marketingEmails": false }),
            ))
            .await
            .unwrap();
        assert_eq!(outcome.value["marketingEmails"], json!(false));
        let opt_out: Option<chrono::NaiveDateTime> =
            sqlx::query_scalar(r#"SELECT "marketingEmailOptOutAt" FROM "user" WHERE id = $1"#)
                .bind(&fx.user)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(opt_out.is_some());

        let outcome = executor
            .execute(call(
                "update_preferences",
                json!({ "marketingEmails": true }),
            ))
            .await
            .unwrap();
        assert_eq!(outcome.value["marketingEmails"], json!(true));
        let opt_out: Option<chrono::NaiveDateTime> =
            sqlx::query_scalar(r#"SELECT "marketingEmailOptOutAt" FROM "user" WHERE id = $1"#)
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
        let (executor, _ctx) = make_executor(&pool, &fx, "user", RunSource::OwnerStarted, 7).await;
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
        let zone: Option<String> =
            sqlx::query_scalar(r#"SELECT timezone FROM "user" WHERE id = $1"#)
                .bind(&fx.user)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(zone.is_none(), "nothing saved: {zone:?}");

        let outcome = executor
            .execute(call(
                "update_preferences",
                json!({ "timezone": "Mars/Olympus" }),
            ))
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
        let (executor, _ctx) =
            make_executor(&pool, &fx, "routine", RunSource::BackgroundHelper, 7).await;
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

async fn approve_all_intended(pool: &PgPool, fx: &Fx) {
    sqlx::query(
        r#"UPDATE external_effects SET status = 'approved'
           WHERE "runId" = $1 AND status = 'intended'"#,
    )
    .bind(&fx.run_id)
    .execute(pool)
    .await
    .unwrap();
}

async fn replay_executor(
    pool: &PgPool,
    fx: &Fx,
    trigger: &str,
    source: RunSource,
) -> Arc<RunToolExecutor> {
    build_pg_executor(
        pool.clone(),
        &scope(fx, trigger, source, 7),
        None,
        AbortSignal::new(),
        None,
        None,
        None,
    )
    .await
    .unwrap()
}

async fn seed_account_rule(
    pool: &PgPool,
    fx: &Fx,
    effect: ActionApprovalEffect,
    kind: ActionApprovalMatchKind,
    value: &str,
) {
    let mut tx = pool.begin().await.unwrap();
    rakazo_db::approval_settings::save_rule(
        &mut tx,
        &MemberScope {
            user_id: &fx.user,
            space_id: &fx.space,
        },
        &rakazo_db::approval_settings::ApprovalRuleInput {
            effect,
            match_kind: kind,
            match_value: value.to_owned(),
        },
        None,
        None,
        false,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
}

async fn rule_counts(pool: &PgPool, fx: &Fx) -> (i64, i64) {
    let account: i64 = sqlx::query_scalar(
        r#"SELECT count(*) FROM user_action_approval_rules WHERE "userId" = $1"#,
    )
    .bind(&fx.user)
    .fetch_one(pool)
    .await
    .unwrap();
    let space: i64 = sqlx::query_scalar(
        r#"SELECT count(*) FROM action_approval_rules
           WHERE "spaceId" = $1 AND "createdByUserId" = $2"#,
    )
    .bind(&fx.space)
    .bind(&fx.user)
    .fetch_one(pool)
    .await
    .unwrap();
    (account, space)
}

fn pending_card(ctx: &Arc<RunToolContext>, execution_id: &str) -> CardPending {
    let state: Arc<PersonGateState> = ctx.areas.get_or_init();
    state.take_card(execution_id).expect("card pending stored")
}

async fn suggest_pause(
    executor: &Arc<RunToolExecutor>,
    ctx: &Arc<RunToolContext>,
    args: Value,
) -> CardPending {
    let call = call("suggest_approval_rule", args);
    let outcome = executor.execute(call.clone()).await.unwrap();
    assert_eq!(outcome.finish, Finish::Pause, "{}", outcome.value);
    assert!(approval_pause_from_result(&outcome.value).is_some());
    pending_card(ctx, &call.execution_id)
}

fn continuation_args(stored: &Value) -> Value {
    let change = stored["change"].clone();
    if stored["matchKind"] == json!("tool") {
        json!({ "change": change, "tool": stored["matchValue"] })
    } else {
        json!({ "change": change, "site": stored["matchValue"] })
    }
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_suggest_pauses_in_every_mode_and_writes_nothing() {
    let _url = test_url();
    // In Never mode only a block suggestion reaches a card (R9);
    // the card still waits for the person (K3).
    let cases: [(&str, Mode, &str, &str); 3] = [
        (
            "sugnever",
            Mode::Never,
            "block",
            "Block \u{201C}Web fetch\u{201D}?",
        ),
        (
            "sugask",
            Mode::Ask,
            "allow",
            "Always allow \u{201C}Web fetch\u{201D}?",
        ),
        (
            "sugauto",
            Mode::Auto,
            "allow",
            "Always allow \u{201C}Web fetch\u{201D}?",
        ),
    ];
    for (tag, mode, change, expected_title) in cases {
        pg_test_schema::with_schema(async |pool| {
            let fx = seed(&pool, tag).await;
            let (executor, ctx) =
                make_executor_mode(&pool, &fx, "user", RunSource::OwnerStarted, 7, mode).await;
            let card = suggest_pause(
                &executor,
                &ctx,
                json!({ "change": change, "tool": "web_fetch" }),
            )
            .await;
            let summary = card.card.as_ref().expect("summary card");
            assert_eq!(summary.title, expected_title);
            assert_eq!(summary.lines[0], "Now: no rule; the approval mode decides");
            assert_eq!(rule_counts(&pool, &fx).await, (0, 0));
            // Deny answers also write nothing.
            sqlx::query(r#"UPDATE external_effects SET status = 'denied' WHERE id = $1"#)
                .bind(&card.row_id)
                .execute(&pool)
                .await
                .unwrap();
            assert_eq!(rule_counts(&pool, &fx).await, (0, 0));
        })
        .await;
    }
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_suggest_apply_writes_exactly_the_stored_request() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "sugapply").await;
        let (executor, ctx) =
            make_executor_mode(&pool, &fx, "user", RunSource::OwnerStarted, 7, Mode::Ask).await;
        let card = suggest_pause(
            &executor,
            &ctx,
            json!({ "change": "allow", "tool": "web_fetch", "reason": "skip   me" }),
        )
        .await;
        let stored = card.effect_request.clone();
        assert_eq!(stored["matchKind"], json!("tool"));
        assert_eq!(stored["matchValue"], json!("web_fetch"));
        approve_all_intended(&pool, &fx).await;
        let replay = replay_executor(&pool, &fx, "user", RunSource::OwnerStarted).await;
        // The continuation calls with other arguments; the stored request wins.
        let outcome = replay
            .execute(call(
                "suggest_approval_rule",
                json!({ "change": "block", "tool": "send_email" }),
            ))
            .await
            .unwrap();
        assert_eq!(outcome.value, json!({ "saved": true, "change": "allow" }));
        assert_eq!(rule_counts(&pool, &fx).await, (1, 0));
        let (effect, value): (String, String) = sqlx::query_as(
            r#"SELECT effect, "matchValue" FROM user_action_approval_rules WHERE "userId" = $1"#,
        )
        .bind(&fx.user)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            (effect.as_str(), value.as_str()),
            ("always_allow", "web_fetch")
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_suggest_changed_since_card_saves_nothing() {
    let _url = test_url();
    // Rule changed between card and answer.
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "sugchanged1").await;
        let (executor, ctx) =
            make_executor_mode(&pool, &fx, "user", RunSource::OwnerStarted, 7, Mode::Ask).await;
        let card = suggest_pause(
            &executor,
            &ctx,
            json!({ "change": "allow", "tool": "web_fetch" }),
        )
        .await;
        seed_account_rule(
            &pool,
            &fx,
            ActionApprovalEffect::Deny,
            ActionApprovalMatchKind::Tool,
            "web_fetch",
        )
        .await;
        approve_all_intended(&pool, &fx).await;
        let replay = replay_executor(&pool, &fx, "user", RunSource::OwnerStarted).await;
        let outcome = replay
            .execute(call(
                "suggest_approval_rule",
                continuation_args(&card.effect_request),
            ))
            .await
            .unwrap();
        assert_eq!(
            outcome.value["error"],
            json!(
                "The user's approval settings changed after the card was shown. Nothing was saved."
            )
        );
        assert_eq!(rule_counts(&pool, &fx).await, (1, 0));
    })
    .await;
    // The space got its own copy between card and answer.
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "sugchanged2").await;
        let (executor, ctx) =
            make_executor_mode(&pool, &fx, "user", RunSource::OwnerStarted, 7, Mode::Ask).await;
        let card = suggest_pause(
            &executor,
            &ctx,
            json!({ "change": "allow", "tool": "web_fetch" }),
        )
        .await;
        sqlx::query(
            r#"INSERT INTO space_setting_overrides ("spaceId", "userId", setting)
               VALUES ($1, $2, 'confirmations')"#,
        )
        .bind(&fx.space)
        .bind(&fx.user)
        .execute(&pool)
        .await
        .unwrap();
        approve_all_intended(&pool, &fx).await;
        let replay = replay_executor(&pool, &fx, "user", RunSource::OwnerStarted).await;
        let outcome = replay
            .execute(call(
                "suggest_approval_rule",
                continuation_args(&card.effect_request),
            ))
            .await
            .unwrap();
        assert_eq!(
            outcome.value["error"],
            json!(
                "The user's approval settings changed after the card was shown. Nothing was saved."
            )
        );
        assert_eq!(rule_counts(&pool, &fx).await, (0, 0));
    })
    .await;
    // The mode became never between card and answer.
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "sugchanged3").await;
        let (executor, ctx) =
            make_executor_mode(&pool, &fx, "user", RunSource::OwnerStarted, 7, Mode::Ask).await;
        let card = suggest_pause(
            &executor,
            &ctx,
            json!({ "change": "allow", "tool": "web_fetch" }),
        )
        .await;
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
        approve_all_intended(&pool, &fx).await;
        let replay = replay_executor(&pool, &fx, "user", RunSource::OwnerStarted).await;
        let outcome = replay
            .execute(call(
                "suggest_approval_rule",
                continuation_args(&card.effect_request),
            ))
            .await
            .unwrap();
        assert_eq!(
            outcome.value["error"],
            json!(
                "The user's approval settings changed after the card was shown. Nothing was saved."
            )
        );
        assert_eq!(rule_counts(&pool, &fx).await, (0, 0));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_suggest_tainted_run_may_only_tighten() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "sugtaint").await;
        let (executor, ctx) =
            make_executor_mode(&pool, &fx, "user", RunSource::OwnerStarted, 7, Mode::Ask).await;
        ctx.state.taint();
        let error = executor
            .execute(call(
                "suggest_approval_rule",
                json!({ "change": "allow", "tool": "web_fetch" }),
            ))
            .await
            .unwrap_err();
        let text = error.to_string();
        assert!(text.contains("approval_rule_suggestion_refused"), "{text}");
        assert!(text.contains(
            "This conversation already holds tool results or outside content, so it cannot suggest loosening a rule. Tell the user they can change it in Settings → Approvals."
        ), "{text}");
        assert_eq!(rule_counts(&pool, &fx).await, (0, 0));
        // Ask tightens from the default: the card still shows.
        let card = suggest_pause(
            &executor,
            &ctx,
            json!({ "change": "ask", "tool": "web_fetch" }),
        )
        .await;
        assert_eq!(card.card.as_ref().unwrap().title, "Always ask before \u{201C}Web fetch\u{201D}?");
    })
    .await;
    // Removing a block while tainted is also loosening.
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "sugtaint2").await;
        seed_account_rule(
            &pool,
            &fx,
            ActionApprovalEffect::Deny,
            ActionApprovalMatchKind::Tool,
            "web_fetch",
        )
        .await;
        let (executor, ctx) =
            make_executor_mode(&pool, &fx, "user", RunSource::OwnerStarted, 7, Mode::Ask).await;
        ctx.state.taint();
        let error = executor
            .execute(call(
                "suggest_approval_rule",
                json!({ "change": "remove", "tool": "web_fetch" }),
            ))
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("cannot suggest loosening a rule"),
            "{error}"
        );
        assert_eq!(rule_counts(&pool, &fx).await, (1, 0));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_suggest_allow_refused_for_always_ask_tools() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "sugalways").await;
        let (executor, ctx) =
            make_executor_mode(&pool, &fx, "user", RunSource::OwnerStarted, 7, Mode::Ask).await;
        let error = executor
            .execute(call(
                "suggest_approval_rule",
                json!({ "change": "allow", "tool": "claim_email_address" }),
            ))
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains(
                "claim_email_address asks every time, so a rule cannot allow it. Leave it as it is."
            ),
            "{error}"
        );
        // Block still gets its card (R6).
        let card = suggest_pause(
            &executor,
            &ctx,
            json!({ "change": "block", "tool": "claim_email_address" }),
        )
        .await;
        assert_eq!(
            card.card.as_ref().unwrap().title,
            "Block \u{201C}Claim email address\u{201D}?"
        );
        assert_eq!(rule_counts(&pool, &fx).await, (0, 0));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_suggest_two_cards_one_target_one_winner() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "sugtwo").await;
        let (executor, ctx) =
            make_executor_mode(&pool, &fx, "user", RunSource::OwnerStarted, 7, Mode::Ask).await;
        let first = suggest_pause(
            &executor,
            &ctx,
            json!({ "change": "allow", "tool": "web_fetch" }),
        )
        .await;
        // The second call pauses again but stores no second card
        // (one shared card per turn); its stored request is the
        // newer intended row.
        let second_call = call(
            "suggest_approval_rule",
            json!({ "change": "allow", "tool": "web_fetch" }),
        );
        let second_outcome = executor.execute(second_call).await.unwrap();
        assert_eq!(second_outcome.finish, Finish::Pause);
        let second_request: Value = sqlx::query_scalar(
            r#"SELECT request FROM external_effects
               WHERE "runId" = $1 AND status = 'intended'
               ORDER BY "createdAt" DESC, id DESC LIMIT 1"#,
        )
        .bind(&fx.run_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        approve_all_intended(&pool, &fx).await;
        let replay = replay_executor(&pool, &fx, "user", RunSource::OwnerStarted).await;
        let one = replay
            .execute(call(
                "suggest_approval_rule",
                continuation_args(&first.effect_request),
            ))
            .await
            .unwrap();
        assert_eq!(one.value, json!({ "saved": true, "change": "allow" }));
        let two = replay
            .execute(call(
                "suggest_approval_rule",
                continuation_args(&second_request),
            ))
            .await
            .unwrap();
        assert_eq!(
            two.value["error"],
            json!(
                "The user's approval settings changed after the card was shown. Nothing was saved."
            )
        );
        assert_eq!(rule_counts(&pool, &fx).await, (1, 0));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_suggest_card_says_which_copy_it_writes() {
    let _url = test_url();
    // Account copy by default.
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "sugacct").await;
        let (executor, ctx) =
            make_executor_mode(&pool, &fx, "user", RunSource::OwnerStarted, 7, Mode::Ask).await;
        let card = suggest_pause(
            &executor,
            &ctx,
            json!({ "change": "block", "site": "Example.COM" }),
        )
        .await;
        let summary = card.card.as_ref().unwrap();
        assert_eq!(
            summary.lines[1],
            "Applies to: your bots in every Space that follows your account approvals"
        );
        assert_eq!(
            summary.lines[2],
            "Covers: fetching, paid requests and new routines that watch this site. Browser pages are not affected."
        );
    })
    .await;
    // Space copy with an override.
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "sugspace").await;
        sqlx::query(
            r#"INSERT INTO space_setting_overrides ("spaceId", "userId", setting)
               VALUES ($1, $2, 'confirmations')"#,
        )
        .bind(&fx.space)
        .bind(&fx.user)
        .execute(&pool)
        .await
        .unwrap();
        let (executor, ctx) =
            make_executor_mode(&pool, &fx, "user", RunSource::OwnerStarted, 7, Mode::Ask).await;
        let card = suggest_pause(
            &executor,
            &ctx,
            json!({ "change": "block", "site": "example.com", "reason": "too   noisy" }),
        )
        .await;
        let summary = card.card.as_ref().unwrap();
        assert_eq!(summary.lines[1], "Applies to: your bots in this Space");
        assert_eq!(summary.lines[3], "Why: too noisy");
        assert_eq!(
            summary.lines[4],
            "You can change it later in Settings → Approvals."
        );
        approve_all_intended(&pool, &fx).await;
        let replay = replay_executor(&pool, &fx, "user", RunSource::OwnerStarted).await;
        let outcome = replay
            .execute(call(
                "suggest_approval_rule",
                continuation_args(&card.effect_request),
            ))
            .await
            .unwrap();
        assert_eq!(outcome.value, json!({ "saved": true, "change": "block" }));
        assert_eq!(rule_counts(&pool, &fx).await, (0, 1));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_suggest_refusal_texts() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "sugtexts").await;
        let (executor, _ctx) =
            make_executor_mode(&pool, &fx, "user", RunSource::OwnerStarted, 7, Mode::Ask).await;
        let cases: Vec<(Value, &str)> = vec![
            (
                json!({ "change": "allow", "tool": "no_such_tool" }),
                "no_such_tool is not a tool this bot has. Use the exact tool name; an app action found through the app catalog is set in that app's permissions in Settings.",
            ),
            (
                json!({ "change": "allow", "tool": "ask_user" }),
                "ask_user only turns to the user, so approval rules do not apply to it.",
            ),
            (
                json!({ "change": "allow", "site": "not a host" }),
                "not a host is not a web address.",
            ),
            (
                json!({ "change": "allow", "tool": "web_fetch", "site": "example.com" }),
                "input: Name exactly one tool or one site.",
            ),
        ];
        for (args, expected) in cases {
            let error = executor
                .execute(call("suggest_approval_rule", args))
                .await
                .unwrap_err();
            assert!(error.to_string().contains(expected), "{error} does not contain {expected}");
        }
        // Already set that way, with exactly one shown rule (R10).
        seed_account_rule(
            &pool,
            &fx,
            ActionApprovalEffect::AlwaysAllow,
            ActionApprovalMatchKind::Tool,
            "web_fetch",
        )
        .await;
        let error = executor
            .execute(call(
                "suggest_approval_rule",
                json!({ "change": "allow", "tool": "web_fetch" }),
            ))
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains(
                "Nothing to change for Web fetch: your rule allows it without asking. Tell the user it is already set that way."
            ),
            "{error}"
        );
    })
    .await;
    // Never mode offers only a block (R9).
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "sugnevertext").await;
        let (executor, _ctx) =
            make_executor_mode(&pool, &fx, "user", RunSource::OwnerStarted, 7, Mode::Never).await;
        let error = executor
            .execute(call(
                "suggest_approval_rule",
                json!({ "change": "allow", "tool": "web_fetch" }),
            ))
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains(
                "This space never asks, so only a block rule takes effect. Tell the user to change the approval mode in Settings → Approvals instead."
            ),
            "{error}"
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_suggest_allow_stops_the_next_ask() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "sugnoask").await;
        let (executor, ctx) =
            make_executor_mode(&pool, &fx, "user", RunSource::OwnerStarted, 7, Mode::Ask).await;
        let card = suggest_pause(
            &executor,
            &ctx,
            json!({ "change": "allow", "tool": "send_email" }),
        )
        .await;
        approve_all_intended(&pool, &fx).await;
        let replay = replay_executor(&pool, &fx, "user", RunSource::OwnerStarted).await;
        let applied = replay
            .execute(call(
                "suggest_approval_rule",
                continuation_args(&card.effect_request),
            ))
            .await
            .unwrap();
        assert_eq!(applied.value, json!({ "saved": true, "change": "allow" }));

        // A fresh executor over the same run: send_email now runs without asking.
        let sent = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let deps = ToolDeps::from_pool(pool.clone(), None);
        let mut registrar = ToolRegistrar::default();
        register_areas(&mut registrar, &deps);
        let sent_flag = Arc::clone(&sent);
        registrar.tool(ToolSpec::effect(
            "send_email",
            "send an email",
            Arc::new(move |_ctx, _call| {
                let sent_flag = Arc::clone(&sent_flag);
                Box::pin(async move {
                    sent_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                    Ok(rakazo_worker::run_tools::reply::ToolReply::new(
                        json!({ "sent": true }),
                    ))
                })
            }),
        ));
        let ctx2 = Arc::new(RunToolContext::new(
            deps,
            scope(&fx, "user", RunSource::OwnerStarted, 7),
            AbortSignal::new(),
            BTreeSet::new(),
        ));
        let registry = Registry::build(registrar, Arc::clone(&ctx2)).await.unwrap();
        ctx2.set_offered(registry.offered.clone());
        let executor2 = Arc::new(RunToolExecutor::new(
            Arc::clone(&ctx2),
            Arc::new(registry),
            Arc::new(Occurrences::new()),
            Arc::new(PersonGate::new(None)),
        ));
        let outcome = executor2
            .execute(call("send_email", json!({ "to": "a@b.c" })))
            .await
            .unwrap();
        assert!(
            sent.load(std::sync::atomic::Ordering::SeqCst),
            "handler ran without a card"
        );
        assert!(
            approval_pause_from_result(&outcome.value).is_none(),
            "{}",
            outcome.value
        );
        assert_eq!(outcome.finish, Finish::Continue);
    })
    .await;
}
