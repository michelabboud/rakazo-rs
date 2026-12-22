#![allow(dead_code, clippy::too_many_arguments)]

//! BIL-4 acceptance: the `read_usage` tool — argument
//! errors, the own-chat refusals, other-bot handling,
//! and the answer shape (rounding, null costs last,
//! routine merge) against seeded usage and runs.

use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;

use chrono::{Duration, NaiveDateTime, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;

use rakazo_adapters::types::AbortSignal;
use rakazo_adapters::types::BoxFuture;
use rakazo_worker::run_tools::context::{
    RunLease, RunScope, RunSource, RunToolContext, RunToolScope, ToolDeps,
};
use rakazo_worker::run_tools::execute::{CallGate, Decision, RunToolExecutor};
use rakazo_worker::run_tools::facts::RunFacts;
use rakazo_worker::run_tools::occurrence::Occurrences;
use rakazo_worker::run_tools::read_usage;
use rakazo_worker::run_tools::registry::{Registry, ToolRegistrar};
use rakazo_worker::run_tools::reply::{PreparedCall, ToolCall};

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

const ARGS_ERROR: &str = "Pass days from 1 to 30 and an optional bot_id.";
const OUTSIDE_ERROR: &str = "Usage is available only in a conversation with the owner.";

struct Fx {
    org: String,
    user_a: String,
    user_b: String,
    space_a: String,
    bot_a: String,
    bot_b: String,
    thread_a: String,
    run_a: String,
    attempt_a: String,
    routine_own: String,
    routine_other: String,
    routine_run_done: String,
    routine_run_failed: String,
}

struct Knobs {
    user: String,
    bot: String,
    private_member: Option<String>,
    group_id: Option<String>,
    trigger: String,
    routine_id: Option<String>,
    source: RunSource,
    facts_owner_started: bool,
    facts_external: bool,
    facts_helper: bool,
}

fn knobs_a(fx: &Fx) -> Knobs {
    Knobs {
        user: fx.user_a.clone(),
        bot: fx.bot_a.clone(),
        private_member: Some(fx.user_a.clone()),
        group_id: None,
        trigger: "user".to_owned(),
        routine_id: None,
        source: RunSource::PrivateChat,
        facts_owner_started: true,
        facts_external: false,
        facts_helper: false,
    }
}

async fn add_user(pool: &PgPool, org: &str, user: &str, name: &str, space: &str) {
    sqlx::query(
        r#"INSERT INTO "organization" (id, slug, name, "createdAt") VALUES ($1, $1, $1, now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(org)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(r#"INSERT INTO "user" (id, email, name, "createdAt", "updatedAt") VALUES ($1, $2, $3, now(), now())"#)
        .bind(user).bind(format!("{user}@example.test")).bind(name).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO "member" (id, "organizationId", "userId", role, "createdAt") VALUES ($1, $2, $3, 'owner', now())"#)
        .bind(format!("member_{user}")).bind(org).bind(user).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", "createdAt") VALUES ($1, $2, $3, $4, now())"#)
        .bind(format!("sm_{user}")).bind(space).bind(org).bind(user).execute(pool).await.unwrap();
}

async fn add_bot(pool: &PgPool, id: &str, space: &str, user: &str, name: &str, thread: &str) {
    sqlx::query(r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "createdAt", "updatedAt") VALUES ($1, $2, $3, $4, 'blue', now(), now())"#)
        .bind(id).bind(space).bind(user).bind(name).execute(pool).await.unwrap();
    if !thread.is_empty() {
        sqlx::query(r#"INSERT INTO threads (id, "spaceId", "userId", "botId", "createdAt") VALUES ($1, $2, $3, $4, now())"#)
            .bind(thread).bind(space).bind(user).bind(id).execute(pool).await.unwrap();
    }
}

async fn seed_task_run(
    pool: &PgPool,
    fx: &Fx,
    run_id: &str,
    status: &str,
    trigger: &str,
    routine_id: Option<&str>,
    span_ms: Option<i64>,
) {
    let task_id = format!("task_{run_id}");
    sqlx::query(r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "createdAt", "updatedAt") VALUES ($1, $2, $3, $4, $5, 'work', $6, now(), now())"#)
        .bind(&task_id).bind(&fx.space_a).bind(&fx.bot_a).bind(&fx.thread_a).bind(&fx.user_a).bind(status).execute(pool).await.unwrap();
    let started = Utc::now().naive_utc() - Duration::days(1);
    let completed = span_ms.map(|ms| started + Duration::milliseconds(ms));
    sqlx::query(r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId", status, trigger, "routineId", "leaseOwner", "leaseFence", "startedAt", "completedAt", "createdAt", "updatedAt") VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, 'worker-test', 7, $10, $11, now(), now())"#)
        .bind(run_id).bind(&fx.space_a).bind(&fx.bot_a).bind(&fx.thread_a).bind(&task_id).bind(&fx.user_a).bind(status).bind(trigger).bind(routine_id).bind(started).bind(completed).execute(pool).await.unwrap();
}

fn day_at(days_ago: i64) -> NaiveDateTime {
    let today = Utc::now().date_naive() - Duration::days(days_ago);
    today.and_hms_opt(12, 0, 0).unwrap()
}

async fn seed_usage(
    pool: &PgPool,
    fx: &Fx,
    id: &str,
    bot: &str,
    run_id: &str,
    provider: &str,
    model: &str,
    input: Option<i32>,
    output: Option<i32>,
    total: Option<i32>,
    cost: Option<f64>,
    at: NaiveDateTime,
) {
    sqlx::query(
        r#"INSERT INTO usage_records
           (id, "spaceId", "botId", "userId", "runId", provider, model,
            "inputTokens", "outputTokens", "totalTokens", "costUsd", "operationKind",
            "fundingSource", "createdAt")
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, 'answer', 'customer', $12)"#,
    )
    .bind(id)
    .bind(&fx.space_a)
    .bind(bot)
    .bind(&fx.user_a)
    .bind(run_id)
    .bind(provider)
    .bind(model)
    .bind(input)
    .bind(output)
    .bind(total)
    .bind(cost)
    .bind(at)
    .execute(pool)
    .await
    .unwrap();
}

async fn seed(pool: &PgPool, tag: &str) -> Fx {
    let run = nonce();
    let m = |s: &str| format!("{s}_{tag}_{run}");
    let fx = Fx {
        org: m("org"),
        user_a: m("usera"),
        user_b: m("userb"),
        space_a: m("spacea"),
        bot_a: m("bota"),
        bot_b: m("botb"),
        thread_a: m("threada"),
        run_a: m("runa"),
        attempt_a: m("atta"),
        routine_own: m("ro"),
        routine_other: m("rx"),
        routine_run_done: m("rrd"),
        routine_run_failed: m("rrf"),
    };
    sqlx::query(r#"INSERT INTO "organization" (id, slug, name, "createdAt") VALUES ($1, $1, $1, now())"#)
        .bind(&fx.org)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(r#"INSERT INTO spaces (id, "organizationId", name) VALUES ($1, $2, 'SA')"#)
        .bind(&fx.space_a)
        .bind(&fx.org)
        .execute(pool)
        .await
        .unwrap();
    add_user(pool, &fx.org, &fx.user_a, "Alice A", &fx.space_a).await;
    add_user(pool, &fx.org, &fx.user_b, "Bob B", &fx.space_a).await;
    add_bot(pool, &fx.bot_a, &fx.space_a, &fx.user_a, "Alpha", &fx.thread_a).await;
    add_bot(pool, &fx.bot_b, &fx.space_a, &fx.user_a, "Beta", "").await;
    seed_task_run(pool, &fx, &fx.run_a, "running", "user", None, None).await;
    sqlx::query(r#"INSERT INTO attempts (id, "runId", fence, status, "startedAt") VALUES ($1, $2, 7, 'running', now())"#)
        .bind(&fx.attempt_a)
        .bind(&fx.run_a)
        .execute(pool)
        .await
        .unwrap();
    for (id, user, name) in [
        (&fx.routine_own, &fx.user_a, "Morning"),
        (&fx.routine_other, &fx.user_b, "Other routine"),
    ] {
        sqlx::query(r#"INSERT INTO routines (id, "spaceId", "botId", "userId", name, prompt, crons, "createdAt", "updatedAt") VALUES ($1, $2, $3, $4, $5, 'work', ARRAY['0 9 * * *'], now(), now())"#)
            .bind(id)
            .bind(&fx.space_a)
            .bind(&fx.bot_a)
            .bind(user)
            .bind(name)
            .execute(pool)
            .await
            .unwrap();
    }
    seed_task_run(
        pool,
        &fx,
        &fx.routine_run_done,
        "completed",
        "routine",
        Some(&fx.routine_own),
        Some(1500),
    )
    .await;
    seed_task_run(
        pool,
        &fx,
        &fx.routine_run_failed,
        "failed",
        "routine",
        Some(&fx.routine_own),
        Some(1000),
    )
    .await;
    // bot_a usage: priced m2, unpriced+partial m1, old row.
    seed_usage(pool, &fx, &m("u1"), &fx.bot_a, &fx.run_a, "openai", "m2", Some(200), Some(100), Some(300), Some(2.25), day_at(6)).await;
    seed_usage(pool, &fx, &m("u2"), &fx.bot_a, &fx.run_a, "anthropic", "m1", Some(100), Some(50), Some(150), Some(0.5), day_at(1)).await;
    seed_usage(pool, &fx, &m("u3"), &fx.bot_a, &fx.run_a, "anthropic", "m1", None, None, Some(15), None, day_at(1)).await;
    seed_usage(pool, &fx, &m("u4"), &fx.bot_a, &fx.run_a, "anthropic", "m1", Some(900), Some(99), Some(999), Some(9.0), day_at(10)).await;
    seed_usage(pool, &fx, &m("u5"), &fx.bot_a, &fx.routine_run_done, "openai", "m2", Some(10), Some(5), Some(15), Some(1.5), day_at(1)).await;
    // bot_b usage: priced, with one row missing its
    // total (the tokens_partial shape).
    seed_usage(pool, &fx, &m("u6"), &fx.bot_b, &fx.run_a, "openai", "m2", Some(40), Some(20), Some(60), Some(3.0), day_at(2)).await;
    seed_usage(pool, &fx, &m("u7"), &fx.bot_b, &fx.run_a, "openai", "m2", Some(5), Some(5), None, Some(0.25), day_at(2)).await;
    fx
}

fn scope(fx: &Fx, k: &Knobs) -> RunToolScope {
    RunToolScope {
        run: RunScope {
            run_id: fx.run_a.clone(),
            task_id: Some(format!("task_{}", fx.run_a)),
            attempt_id: Some(fx.attempt_a.clone()),
            space_id: fx.space_a.clone(),
            organization_id: fx.org.clone(),
            bot_id: k.bot.clone(),
            bot_name: "Alpha".to_owned(),
            bot_owner_id: fx.user_a.clone(),
            user_id: k.user.clone(),
            thread_id: fx.thread_a.clone(),
            group_id: k.group_id.clone(),
            private_member_id: k.private_member.clone(),
            trigger: k.trigger.clone(),
            routine_id: k.routine_id.clone(),
            source_message_id: None,
            client_nonce: None,
            timezone: None,
        },
        source: k.source,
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
        email_inbox: false,
        email_send: false,
        email_claim: false,
    }
}

async fn make_executor(
    pool: &PgPool,
    fx: &Fx,
    k: &Knobs,
) -> (Arc<RunToolExecutor>, Arc<RunToolContext>) {
    let deps = ToolDeps::from_pool(pool.clone(), None);
    let mut registrar = ToolRegistrar::default();
    read_usage::register(&mut registrar, &deps);
    let ctx = Arc::new(RunToolContext::new(
        deps,
        scope(fx, k),
        AbortSignal::new(),
        BTreeSet::new(),
    ));
    let registry = Registry::build(registrar, Arc::clone(&ctx))
        .await
        .expect("registry builds");
    ctx.set_offered(registry.offered.clone());
    ctx.set_facts(RunFacts {
        owner_started: k.facts_owner_started,
        external: k.facts_external,
        helper_started: k.facts_helper,
        trigger: k.trigger.clone(),
        ..Default::default()
    });
    let executor = Arc::new(RunToolExecutor::new(
        Arc::clone(&ctx),
        Arc::new(registry),
        Arc::new(Occurrences::new()),
        Arc::new(AllowGate),
    ));
    (executor, ctx)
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

fn call(args: Value) -> ToolCall {
    ToolCall {
        name: "read_usage".to_owned(),
        args,
        execution_id: format!("exec-{}", nonce()),
        effect_id: None,
        effect_key: format!("effect-{}", nonce()),
        observer: None,
        previously_started: false,
    }
}

async fn run(exec: &RunToolExecutor, args: Value) -> Value {
    exec.execute(call(args))
        .await
        .expect("tool offered in this context")
        .value
}

/// A refusal may surface as the handler's error value
/// or as the executor hiding the tool; either way the
/// tool must not answer.
async fn assert_refused(exec: &RunToolExecutor, label: &str) {
    if let Ok(out) = exec.execute(call(json!({}))).await {
        assert_eq!(out.value["error"], OUTSIDE_ERROR, "{label}: {out:?}");
    }
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_read_usage_args_and_refusals() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "args").await;
        let (exec, _ctx) = make_executor(&pool, &fx, &knobs_a(&fx)).await;

        for bad in [
            json!({ "days": 0 }),
            json!({ "days": 31 }),
            json!({ "days": 1.5 }),
            json!({ "days": "7" }),
            json!({ "bot_id": "" }),
            json!({ "bot_id": "   " }),
            json!({ "bot_id": 42 }),
        ] {
            // The executor's schema gate refuses wrong
            // types before the handler; in-range values
            // reach the handler's own args error.
            if let Ok(out) = exec.execute(call(bad.clone())).await {
                assert_eq!(out.value["error"], ARGS_ERROR, "args {bad}: {out:?}");
            }
        }
        // Unknown keys: TS strips them; the executor's
        // schema gate refuses them outright instead.
        if let Ok(out) = exec.execute(call(json!({ "days": 7, "bogus": 1 }))).await {
            assert!(out.value.get("error").is_none(), "{out:?}");
        }

        // Not owner-started.
        let mut k = knobs_a(&fx);
        k.facts_owner_started = false;
        let (exec, _c) = make_executor(&pool, &fx, &k).await;
        assert_refused(&exec, "not owner-started").await;

        // Messaging channel (outside source).
        let mut k = knobs_a(&fx);
        k.source = RunSource::Outside;
        k.facts_external = true;
        k.private_member = None;
        let (exec, _c) = make_executor(&pool, &fx, &k).await;
        assert_refused(&exec, "messaging channel").await;

        // Group chat.
        let mut k = knobs_a(&fx);
        k.group_id = Some("group-x".to_owned());
        k.private_member = None;
        k.source = RunSource::Group;
        let (exec, _c) = make_executor(&pool, &fx, &k).await;
        assert_refused(&exec, "group chat").await;

        // Another member's private chat.
        let mut k = knobs_a(&fx);
        k.private_member = Some(fx.user_b.clone());
        let (exec, _c) = make_executor(&pool, &fx, &k).await;
        assert_refused(&exec, "other member private chat").await;

        // A routine written by someone else.
        let mut k = knobs_a(&fx);
        k.trigger = "routine".to_owned();
        k.routine_id = Some(fx.routine_other.clone());
        let (exec, _c) = make_executor(&pool, &fx, &k).await;
        assert_refused(&exec, "other's routine").await;

        // A run that received an outside message first.
        let steer_msg = format!("steermsg_{}", nonce());
        sqlx::query(
            r#"INSERT INTO messages (id, "threadId", seq, role, blocks)
               VALUES ($1, $2, 900001, 'user', '[]'::jsonb)"#,
        )
        .bind(&steer_msg)
        .bind(&fx.thread_a)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO steering_messages (id, "runId", "botId", "userId", "messageId", "claimedAt", "originTrigger")
               VALUES ($1, $2, $3, $4, $5, now(), 'messaging')"#,
        )
        .bind(format!("steer_{}", nonce()))
        .bind(&fx.run_a)
        .bind(&fx.bot_a)
        .bind(&fx.user_a)
        .bind(&steer_msg)
        .execute(&pool)
        .await
        .unwrap();
        let (exec, _c) = make_executor(&pool, &fx, &knobs_a(&fx)).await;
        assert_refused(&exec, "received outside message").await;
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_read_usage_answers() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "ans").await;

        // Bot-owner fallback: no private member, the bot
        // belongs to the run's user.
        let mut k = knobs_a(&fx);
        k.private_member = None;
        k.source = RunSource::OwnerStarted;
        let (exec, _c) = make_executor(&pool, &fx, &k).await;
        let out = run(&exec, json!({})).await;
        assert_eq!(out["days"], 7, "{out}");
        assert_eq!(out["bot_id"], fx.bot_a, "{out}");
        assert_eq!(out["totals"]["calls"], 4, "{out}");
        // One incomplete row nulls every sum (TS rule).
        assert_eq!(out["totals"]["cost_usd"], Value::Null, "{out}");
        assert_eq!(out["totals"]["input_tokens"], Value::Null, "{out}");
        assert_eq!(out["totals"]["unpriced_calls"], 1, "{out}");
        // Every row has a total, so no partial flag.
        assert!(out["totals"].get("tokens_partial").is_none(), "{out}");
        // By cost: priced m2 first, null-cost m1 last.
        let by_cost = out["top_models_by_cost"].as_array().unwrap();
        assert_eq!(by_cost[0]["model"], "m2", "{out}");
        assert_eq!(by_cost[0]["cost_usd"], 3.75, "{out}");
        assert_eq!(by_cost[1]["model"], "m1", "{out}");
        assert_eq!(by_cost[1]["cost_usd"], Value::Null, "{out}");
        // Routines: merged health with spend, slowest rounded.
        let routines = out["routines"].as_array().unwrap();
        let morning = routines
            .iter()
            .find(|r| r["name"] == "Morning")
            .expect("own routine listed");
        assert_eq!(morning["runs"], 2, "{morning}");
        assert_eq!(morning["failures"], 1, "{morning}");
        assert_eq!(morning["slowest_run_seconds"], 2, "{morning}");
        assert_eq!(morning["cost_usd"], 1.5, "{morning}");
        assert_eq!(out["routines_complete"], true, "{out}");

        // A wider window picks up the older row.
        let out30 = run(&exec, json!({ "days": 30 })).await;
        assert_eq!(out30["totals"]["calls"], 5, "{out30}");

        // Other bot in the space: a row without a total
        // flags the partial token sum.
        let other = run(&exec, json!({ "bot_id": fx.bot_b.clone() })).await;
        assert_eq!(other["totals"]["calls"], 2, "{other}");
        assert_eq!(other["totals"]["cost_usd"], 3.25, "{other}");
        assert_eq!(other["totals"]["tokens_partial"], true, "{other}");
        assert_eq!(other["totals"]["unpriced_calls"], 0, "{other}");

        // Unknown bot id.
        let unknown = run(&exec, json!({ "bot_id": "nope" })).await;
        assert_eq!(
            unknown["error"],
            "No bot with id \"nope\". Call list_fleet for ids.",
            "{unknown}"
        );

        // Own routine run: allowed.
        let mut k = knobs_a(&fx);
        k.trigger = "routine".to_owned();
        k.routine_id = Some(fx.routine_own.clone());
        let (exec_r, _c) = make_executor(&pool, &fx, &k).await;
        let out_r = run(&exec_r, json!({})).await;
        assert!(out_r.get("error").is_none(), "{out_r}");

        // Stateless: a fresh executor answers identically.
        let (exec2, _c) = make_executor(&pool, &fx, &knobs_a(&fx)).await;
        let again = run(&exec2, json!({})).await;
        let first = run(&exec, json!({})).await;
        assert_eq!(again, first);
    })
    .await;
}
