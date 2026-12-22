#![allow(dead_code, clippy::too_many_arguments)]

//! TOOL-24 gated PG acceptance: the four cloud-agent
//! run tools and the `cloud_agent.poll` job over the
//! emulator provider. Ported from TS
//! `cloud-agent.postgres.test.ts` (service and poll
//! cases; the T3 Code section lands with TOOL-26).

use std::collections::HashSet;
use std::sync::Arc;

use serde_json::{Value, json};
use sqlx::{PgPool, Row};

use rakazo_adapters::cloud_agents::CloudAgentConnection;
use rakazo_adapters::cloud_agents::emulator::EmulatorCloudAgentProvider;
use rakazo_adapters::types::AbortSignal;
use rakazo_db::queue::PgJobQueue;
use rakazo_worker::cloud_agent_poll::{CloudAgentPollDeps, poll_cloud_agent};
use rakazo_worker::run_tools::cloud_agents;
use rakazo_worker::run_tools::context::{
    RunLease, RunScope, RunSource, RunToolContext, RunToolScope, ToolDeps,
};
use rakazo_worker::run_tools::execute::{NoPersonGate, RunToolExecutor};
use rakazo_worker::run_tools::occurrence::Occurrences;
use rakazo_worker::run_tools::registry::{Registry, ToolRegistrar};
use rakazo_worker::run_tools::reply::{ToolCall, ToolError};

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
            .map(|d| d.as_nanos() % 1_000_000_000)
            .unwrap_or(0)
    )
}

struct Fx {
    org: String,
    user: String,
    user2: String,
    space: String,
    space2: String,
    bot: String,
    thread: String,
    task: String,
    run_id: String,
}

async fn seed(pool: &PgPool, tag: &str) -> Fx {
    let run = nonce();
    let fx = Fx {
        org: format!("org_{tag}_{run}"),
        user: format!("user_{tag}_{run}"),
        user2: format!("user2_{tag}_{run}"),
        space: format!("space_{tag}_{run}"),
        space2: format!("space2_{tag}_{run}"),
        bot: format!("bot_{tag}_{run}"),
        thread: format!("thread_{tag}_{run}"),
        task: format!("task_{tag}_{run}"),
        run_id: format!("run_{tag}_{run}"),
    };
    let orgs = sqlx::query(
        r#"INSERT INTO "organization" (id, slug, name, "createdAt") VALUES ($1, $1, $1, now())"#,
    )
    .bind(&fx.org);
    orgs.execute(pool).await.unwrap();
    for user in [&fx.user, &fx.user2] {
        sqlx::query(
            r#"INSERT INTO "user" (id, email, name, "createdAt", "updatedAt") VALUES ($1, $2, $1, now(), now())"#,
        )
        .bind(user)
        .bind(format!("{user}@example.test"))
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO "member" (id, "organizationId", "userId", role, "createdAt") VALUES ($1, $2, $3, 'owner', now())"#,
        )
        .bind(format!("member_{user}"))
        .bind(&fx.org)
        .bind(user)
        .execute(pool)
        .await
        .unwrap();
    }
    for space in [&fx.space, &fx.space2] {
        sqlx::query(r#"INSERT INTO spaces (id, "organizationId", name) VALUES ($1, $2, 'S')"#)
            .bind(space)
            .bind(&fx.org)
            .execute(pool)
            .await
            .unwrap();
    }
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
    sqlx::query(
        r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", "createdAt") VALUES ($1, $2, $3, $4, now())"#,
    )
    .bind(format!("sm2_{}", fx.user2))
    .bind(&fx.space)
    .bind(&fx.org)
    .bind(&fx.user2)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", "createdAt") VALUES ($1, $2, $3, $4, now())"#,
    )
    .bind(format!("smx_{}", fx.user))
    .bind(&fx.space2)
    .bind(&fx.org)
    .bind(&fx.user)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "createdAt", "updatedAt") VALUES ($1, $2, $3, 'B', 'blue', 'shared', now(), now())"#,
    )
    .bind(&fx.bot)
    .bind(&fx.space)
    .bind(&fx.user)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO threads (id, "spaceId", "userId", "botId", "createdAt") VALUES ($1, $2, $3, $4, now())"#,
    )
    .bind(&fx.thread)
    .bind(&fx.space)
    .bind(&fx.user)
    .bind(&fx.bot)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "createdAt", "updatedAt") VALUES ($1, $2, $3, $4, $5, 'work', 'running', now(), now())"#,
    )
    .bind(&fx.task)
    .bind(&fx.space)
    .bind(&fx.bot)
    .bind(&fx.thread)
    .bind(&fx.user)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId", status, trigger, "leaseOwner", "leaseFence", "createdAt", "updatedAt") VALUES ($1, $2, $3, $4, $5, $6, 'running', 'user', 'worker-test', 7, now(), now())"#,
    )
    .bind(&fx.run_id)
    .bind(&fx.space)
    .bind(&fx.bot)
    .bind(&fx.thread)
    .bind(&fx.task)
    .bind(&fx.user)
    .execute(pool)
    .await
    .unwrap();
    fx
}

struct Rig {
    provider: Arc<EmulatorCloudAgentProvider>,
    connection: Arc<CloudAgentConnection>,
    poll_deps: Arc<CloudAgentPollDeps>,
}

fn rig(pool: &PgPool) -> Rig {
    let provider = Arc::new(EmulatorCloudAgentProvider::default());
    let connection = Arc::new(CloudAgentConnection {
        provider: provider.clone() as Arc<dyn rakazo_adapters::cloud_agents::CloudAgentProvider>,
        key: "emulator".to_owned(),
        base_url: None,
        space_id: None,
    });
    let poll_deps = CloudAgentPollDeps {
        pool: pool.clone(),
        ring: None,
        queue: Arc::new(PgJobQueue::new(pool.clone())),
        deployment: Some(connection.clone()),
        user_cloud_agents: None,
    };
    Rig {
        provider,
        connection,
        poll_deps: Arc::new(poll_deps),
    }
}

fn make_scope(
    fx: &Fx,
    user: &str,
    space: &str,
    configured: bool,
    cleanup: bool,
) -> RunToolScope {
    RunToolScope {
        run: RunScope {
            run_id: fx.run_id.clone(),
            task_id: Some(fx.task.clone()),
            attempt_id: None,
            space_id: space.to_owned(),
            organization_id: fx.org.clone(),
            bot_id: fx.bot.clone(),
            bot_name: "B".to_owned(),
            bot_owner_id: fx.user.clone(),
            user_id: user.to_owned(),
            thread_id: fx.thread.clone(),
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
        cloud_agent_configured: configured,
        cloud_agent_cleanup: cleanup,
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

async fn make_ctx(
    pool: &PgPool,
    rig: &Rig,
    scope: RunToolScope,
) -> (Arc<RunToolContext>, Arc<Registry>) {
    let mut deps = ToolDeps::from_pool(pool.clone(), None);
    deps.cloud_agent = Some(rig.connection.clone());
    let mut registrar = ToolRegistrar::default();
    cloud_agents::register(&mut registrar, &deps);
    let ctx = Arc::new(RunToolContext::new(
        deps,
        scope,
        AbortSignal::new(),
        std::collections::BTreeSet::new(),
    ));
    let registry = Registry::build(registrar, Arc::clone(&ctx))
        .await
        .expect("registry builds");
    ctx.set_offered(registry.offered.clone());
    (ctx, Arc::new(registry))
}

fn call(name: &str, args: Value, effect_key: &str) -> ToolCall {
    ToolCall {
        name: name.to_owned(),
        args,
        execution_id: format!("exec-{}", nonce()),
        effect_id: None,
        effect_key: effect_key.to_owned(),
        observer: None,
        previously_started: false,
    }
}

/// Call one tool's handler the way the TS service
/// test does: prepare has already run in production,
/// so the handler sees validated arguments.
async fn call_tool(
    pool: &PgPool,
    rig: &Rig,
    scope: RunToolScope,
    name: &str,
    args: Value,
    effect_key: &str,
) -> Result<Value, ToolError> {
    let (ctx, registry) = make_ctx(pool, rig, scope).await;
    let spec = registry.spec(name).expect("tool registered");
    let reply = (spec.handler)(ctx, call(name, args, effect_key)).await?;
    Ok(reply.value)
}

fn failed_text(error: &ToolError) -> String {
    match error {
        ToolError::Failed(text) => text.clone(),
        other => panic!("expected failed, got {other:?}"),
    }
}

async fn agent_row(pool: &PgPool, id: &str) -> Option<sqlx::postgres::PgRow> {
    sqlx::query("SELECT * FROM cloud_agents WHERE id = $1")
        .bind(id)
        .fetch_optional(pool)
        .await
        .unwrap()
}

async fn agent_count(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM cloud_agents")
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn wake_prompts(pool: &PgPool) -> Vec<String> {
    sqlx::query(
        r#"SELECT t.prompt AS prompt FROM runs r JOIN tasks t ON t.id = r."taskId"
            WHERE r.trigger = 'cloud_agent' ORDER BY r."createdAt", r.id"#,
    )
    .fetch_all(pool)
    .await
    .unwrap()
    .iter()
    .map(|row| row.get::<String, _>("prompt"))
    .collect()
}

async fn card_block(pool: &PgPool, message_id: &str) -> Value {
    let blocks: Value = sqlx::query_scalar("SELECT blocks FROM messages WHERE id = $1")
        .bind(message_id)
        .fetch_one(pool)
        .await
        .unwrap();
    blocks[0].clone()
}

async fn poll_until_terminal(rig: &Rig, id: &str) -> sqlx::postgres::PgRow {
    for _ in 0..10 {
        poll_cloud_agent(&rig.poll_deps, id).await.expect("poll");
        let row = agent_row(&rig.poll_deps.pool, id).await.expect("row");
        if row.get::<String, _>("status") != "running" {
            return row;
        }
    }
    panic!("agent {id} never reached a terminal status");
}

async fn launch_agent(pool: &PgPool, rig: &Rig, fx: &Fx, key: &str) -> Value {
    let scope = make_scope(fx, &fx.user.clone(), &fx.space.clone(), true, false);
    call_tool(
        pool,
        rig,
        scope,
        "cloud_agent_launch",
        json!({ "prompt": "Fix the failing test" }),
        key,
    )
    .await
    .expect("launch")
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn launch_card_poll_finish_and_wake_once() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "launch").await;
        let rig = rig(&pool);

        let launched = launch_agent(&pool, &rig, &fx, "op-launch").await;
        let agent_id = launched["id"].as_str().expect("agent id").to_owned();
        assert_eq!(launched["title"], "Fix the failing test");
        assert_eq!(launched["status"], "running");
        let row = agent_row(&pool, &agent_id).await.expect("row");
        assert_eq!(row.get::<String, _>("providerKey"), "emulator");
        assert_eq!(
            row.get::<Value, _>("launchRequest"),
            json!({ "prompt": "Fix the failing test" })
        );
        let message_id = row.get::<Option<String>, _>("messageId").expect("message");
        let block = card_block(&pool, &message_id).await;
        assert_eq!(block["kind"], "cloud_agent");
        assert_eq!(block["agentId"], agent_id);
        assert_eq!(block["status"], "running");
        // Nothing remote happened yet: intent first.
        assert_eq!(rig.provider.agent_count(), 0);

        poll_cloud_agent(&rig.poll_deps, &agent_id).await.expect("poll dispatch");
        let row = agent_row(&pool, &agent_id).await.expect("row");
        assert!(row.get::<Option<String>, _>("remoteId").is_some(), "remote id stored");
        assert_eq!(row.get::<Value, _>("launchRequest"), json!({}));
        assert_eq!(rig.provider.agent_count(), 1);

        let finished = poll_until_terminal(&rig, &agent_id).await;
        assert_eq!(finished.get::<String, _>("status"), "finished");
        assert!(finished.get::<Option<chrono::NaiveDateTime>, _>("nextPollAt").is_none());
        let block = card_block(&pool, &message_id).await;
        assert_eq!(block["status"], "finished");
        let wakes = wake_prompts(&pool).await;
        assert_eq!(
            wakes,
            vec![format!(
                "Cloud agent {agent_id} is finished. Use cloud_agent_status to inspect its result."
            )]
        );
        let events: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM events WHERE type = 'thread.cloud_agent'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(events >= 1, "card change events landed: {events}");
        let wake_jobs: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM rakazo_jobs WHERE task = 'run.continue'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(wake_jobs, 1);

        // A later poll cannot wake twice.
        poll_cloud_agent(&rig.poll_deps, &agent_id).await.expect("poll again");
        assert_eq!(wake_prompts(&pool).await.len(), 1);
    })
    .await;
}

async fn finished_agent(
    pool: &PgPool,
    rig: &Rig,
    fx: &Fx,
    key: &str,
) -> String {
    let launched = launch_agent(pool, rig, fx, key).await;
    let agent_id = launched["id"].as_str().expect("id").to_owned();
    let row = poll_until_terminal(rig, &agent_id).await;
    assert_eq!(row.get::<String, _>("status"), "finished");
    agent_id
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn reply_waits_dispatches_and_wakes_second_generation() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "reply").await;
        let rig = rig(&pool);
        let launched = launch_agent(&pool, &rig, &fx, "op-reply").await;
        let agent_id = launched["id"].as_str().expect("id").to_owned();
        let reply_args = json!({ "id": agent_id.clone(), "prompt": "Also add tests" });

        // Nothing remote yet: the reply waits.
        let scope = make_scope(&fx, &fx.user.clone(), &fx.space.clone(), true, false);
        let error = call_tool(&pool, &rig, scope, "cloud_agent_reply", reply_args.clone(), "op-r1")
            .await
            .expect_err("reply before dispatch");
        assert_eq!(
            failed_text(&error),
            "Wait for the current cloud agent operation to finish."
        );

        poll_cloud_agent(&rig.poll_deps, &agent_id).await.expect("dispatch");
        // Still running remotely: the reply waits.
        let scope = make_scope(&fx, &fx.user.clone(), &fx.space.clone(), true, false);
        let error = call_tool(&pool, &rig, scope, "cloud_agent_reply", reply_args.clone(), "op-r2")
            .await
            .expect_err("reply while running");
        assert_eq!(
            failed_text(&error),
            "Wait for the current cloud agent operation to finish."
        );

        let finished = poll_until_terminal(&rig, &agent_id).await;
        assert_eq!(finished.get::<String, _>("status"), "finished");
        let first_run = finished
            .get::<Option<String>, _>("latestRunId")
            .expect("first run");

        let scope = make_scope(&fx, &fx.user.clone(), &fx.space.clone(), true, false);
        let accepted = call_tool(&pool, &rig, scope, "cloud_agent_reply", reply_args.clone(), "op-r3")
            .await
            .expect("reply accepted");
        // The dispatch mark is not set yet, so no
        // followupPending marker rides the result.
        assert_eq!(accepted["followupPending"], Value::Null);
        assert_eq!(accepted["status"], "running");
        let row = agent_row(&pool, &agent_id).await.expect("row");
        assert_eq!(row.get::<i32, _>("generation"), 1);
        assert_eq!(
            row.get::<Value, _>("followup"),
            json!({ "prompt": "Also add tests" })
        );

        // A second overlapping reply waits.
        let scope = make_scope(&fx, &fx.user.clone(), &fx.space.clone(), true, false);
        let error = call_tool(&pool, &rig, scope, "cloud_agent_reply", reply_args.clone(), "op-r4")
            .await
            .expect_err("overlapping reply");
        assert_eq!(
            failed_text(&error),
            "Wait for the current cloud agent operation to finish."
        );

        poll_cloud_agent(&rig.poll_deps, &agent_id).await.expect("dispatch followup");
        let row = agent_row(&pool, &agent_id).await.expect("row");
        assert!(row.get::<Option<Value>, _>("followup").is_none());
        let second_run = row
            .get::<Option<String>, _>("latestRunId")
            .expect("second run");
        assert_ne!(second_run, first_run);

        let finished = poll_until_terminal(&rig, &agent_id).await;
        assert_eq!(finished.get::<String, _>("status"), "finished");
        assert_eq!(wake_prompts(&pool).await.len(), 2, "one wake per generation");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn lost_reply_response_recovers_without_resend() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "lostreply").await;
        let rig = rig(&pool);
        let agent_id = finished_agent(&pool, &rig, &fx, "op-lost").await;
        let remote_id = agent_row(&pool, &agent_id)
            .await
            .expect("row")
            .get::<Option<String>, _>("remoteId")
            .expect("remote");
        let scope = make_scope(&fx, &fx.user.clone(), &fx.space.clone(), true, false);
        call_tool(
            &pool,
            &rig,
            scope,
            "cloud_agent_reply",
            json!({ "id": agent_id.clone(), "prompt": "again" }),
            "op-lr1",
        )
        .await
        .expect("reply accepted");

        rig.provider.set_lose_next_reply_response();
        poll_cloud_agent(&rig.poll_deps, &agent_id).await.expect("poll loses response");
        let row = agent_row(&pool, &agent_id).await.expect("row");
        assert!(row.get::<Option<Value>, _>("followup").is_some(), "followup kept");
        assert!(row.get::<Option<chrono::NaiveDateTime>, _>("followupDispatchedAt").is_some());
        assert_eq!(rig.provider.run_count(&remote_id), 2, "the reply did land");

        // The next poll sees the new run in the list
        // and finishes without sending a second reply.
        poll_cloud_agent(&rig.poll_deps, &agent_id).await.expect("poll recovers");
        let row = agent_row(&pool, &agent_id).await.expect("row");
        assert!(row.get::<Option<Value>, _>("followup").is_none());
        assert_eq!(rig.provider.run_count(&remote_id), 2, "no resend happened");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn rate_limit_on_baseline_read_resends_followup() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "ratelimit").await;
        let rig = rig(&pool);
        let agent_id = finished_agent(&pool, &rig, &fx, "op-rate").await;
        let scope = make_scope(&fx, &fx.user.clone(), &fx.space.clone(), true, false);
        call_tool(
            &pool,
            &rig,
            scope,
            "cloud_agent_reply",
            json!({ "id": agent_id.clone(), "prompt": "again" }),
            "op-rt1",
        )
        .await
        .expect("reply accepted");

        rig.provider.set_fail_next_request(429);
        poll_cloud_agent(&rig.poll_deps, &agent_id).await.expect("poll rate limited");
        let row = agent_row(&pool, &agent_id).await.expect("row");
        assert!(row.get::<Option<Value>, _>("followup").is_some(), "resend later");
        assert!(row.get::<Option<chrono::NaiveDateTime>, _>("followupDispatchedAt").is_none());
        assert_eq!(row.get::<i32, _>("errorCount"), 1);

        poll_cloud_agent(&rig.poll_deps, &agent_id).await.expect("poll resends");
        let row = agent_row(&pool, &agent_id).await.expect("row");
        assert!(row.get::<Option<Value>, _>("followup").is_none());
        assert_eq!(row.get::<String, _>("status"), "running");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn cancel_before_and_after_dispatch() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "cancel").await;
        let rig = rig(&pool);

        // Before dispatch: cancelled locally, the
        // provider never sees it.
        let launched = launch_agent(&pool, &rig, &fx, "op-c1").await;
        let early = launched["id"].as_str().expect("id").to_owned();
        let scope = make_scope(&fx, &fx.user.clone(), &fx.space.clone(), true, false);
        let cancelled = call_tool(
            &pool,
            &rig,
            scope,
            "cloud_agent_cancel",
            json!({ "id": early.clone() }),
            "op-cx1",
        )
        .await
        .expect("cancel");
        assert_eq!(cancelled["cancellationPending"], true);
        poll_cloud_agent(&rig.poll_deps, &early).await.expect("poll");
        let row = agent_row(&pool, &early).await.expect("row");
        assert_eq!(row.get::<String, _>("status"), "cancelled");
        assert_eq!(row.get::<Value, _>("launchRequest"), json!({}));
        assert_eq!(rig.provider.agent_count(), 0);

        // After dispatch: cancelled remotely.
        let launched = launch_agent(&pool, &rig, &fx, "op-c2").await;
        let agent_id = launched["id"].as_str().expect("id").to_owned();
        poll_cloud_agent(&rig.poll_deps, &agent_id).await.expect("dispatch");
        let scope = make_scope(&fx, &fx.user.clone(), &fx.space.clone(), true, false);
        call_tool(
            &pool,
            &rig,
            scope,
            "cloud_agent_cancel",
            json!({ "id": agent_id.clone() }),
            "op-cx2",
        )
        .await
        .expect("cancel");
        let row = poll_until_terminal(&rig, &agent_id).await;
        assert_eq!(row.get::<String, _>("status"), "cancelled");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn launch_replay_and_scope_change() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "replay").await;
        let rig = rig(&pool);
        let first = launch_agent(&pool, &rig, &fx, "op-replay").await;
        let scope = make_scope(&fx, &fx.user.clone(), &fx.space.clone(), true, false);
        let again = call_tool(
            &pool,
            &rig,
            scope,
            "cloud_agent_launch",
            json!({ "prompt": "A different prompt" }),
            "op-replay",
        )
        .await
        .expect("replay launch");
        assert_eq!(again["id"], first["id"]);
        assert_eq!(agent_count(&pool).await, 1);

        // A row found under another scope refuses.
        let mut conn = pool.acquire().await.unwrap();
        rakazo_db::cloud_agents::insert(
            &mut conn,
            &rakazo_db::cloud_agents::NewCloudAgent {
                operation_key: "op-foreign",
                provider_key: "emulator",
                space_id: &fx.space2,
                user_id: &fx.user,
                bot_id: &fx.bot,
                thread_id: &fx.thread,
                title: "Foreign",
                launch_request: &json!({ "prompt": "x" }),
            },
        )
        .await
        .unwrap();
        let scope = make_scope(&fx, &fx.user.clone(), &fx.space.clone(), true, false);
        let error = call_tool(
            &pool,
            &rig,
            scope,
            "cloud_agent_launch",
            json!({ "prompt": "x" }),
            "op-foreign",
        )
        .await
        .expect_err("scope change");
        assert_eq!(failed_text(&error), "Cloud agent operation scope changed");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn status_isolation_and_offer() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "iso").await;
        let rig = rig(&pool);
        let launched = launch_agent(&pool, &rig, &fx, "op-iso").await;
        let agent_id = launched["id"].as_str().expect("id").to_owned();

        // Unknown id, another person, another space.
        for (user, space) in [
            (fx.user.clone(), fx.space.clone()),
            (fx.user2.clone(), fx.space.clone()),
            (fx.user.clone(), fx.space2.clone()),
        ] {
            let scope = make_scope(&fx, &user, &space, true, false);
            let error = if user == fx.user && space == fx.space {
                call_tool(
                    &pool,
                    &rig,
                    scope,
                    "cloud_agent_status",
                    json!({ "id": "missing" }),
                    "op-x",
                )
                .await
                .expect_err("unknown")
            } else {
                call_tool(
                    &pool,
                    &rig,
                    scope,
                    "cloud_agent_status",
                    json!({ "id": agent_id.clone() }),
                    "op-x",
                )
                .await
                .expect_err("foreign")
            };
            assert_eq!(failed_text(&error), "Unknown cloud agent.", "{user} {space}");
        }

        // Offer rules (T24-3) through the registry.
        for (configured, cleanup, expected) in [
            (true, false, 4usize),
            (false, false, 0),
            (false, true, 2),
        ] {
            let scope = make_scope(&fx, &fx.user.clone(), &fx.space.clone(), configured, cleanup);
            let (_ctx, registry) = make_ctx(&pool, &rig, scope).await;
            assert_eq!(registry.catalog().len(), expected, "{configured} {cleanup}");
            if !configured && cleanup {
                let names: Vec<String> =
                    registry.catalog().iter().map(|tool| tool.name.clone()).collect();
                assert_eq!(
                    names,
                    vec![
                        "cloud_agent_status".to_owned(),
                        "cloud_agent_cancel".to_owned()
                    ]
                );
            }
        }
    })
    .await;
}


#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn abandoned_agents_cancel_without_wake() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "abandon").await;
        let rig = rig(&pool);

        // Membership revoked before dispatch: cancelled
        // locally, nobody woken.
        let launched = launch_agent(&pool, &rig, &fx, "op-a1").await;
        let early = launched["id"].as_str().expect("id").to_owned();
        sqlx::query("DELETE FROM space_members WHERE \"spaceId\" = $1 AND \"userId\" = $2")
            .bind(&fx.space)
            .bind(&fx.user)
            .execute(&pool)
            .await
            .unwrap();
        poll_cloud_agent(&rig.poll_deps, &early).await.expect("poll");
        let row = agent_row(&pool, &early).await.expect("row");
        assert_eq!(row.get::<String, _>("status"), "cancelled");
        assert_eq!(rig.provider.agent_count(), 0);
        assert!(wake_prompts(&pool).await.is_empty());

        // Bot archived after dispatch: cancelled
        // remotely, still no wake.
        sqlx::query(
            r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", "createdAt") VALUES ($1, $2, $3, $4, now())"#,
        )
        .bind(format!("sm_back_{}", fx.user))
        .bind(&fx.space)
        .bind(&fx.org)
        .bind(&fx.user)
        .execute(&pool)
        .await
        .unwrap();
        let launched = launch_agent(&pool, &rig, &fx, "op-a2").await;
        let agent_id = launched["id"].as_str().expect("id").to_owned();
        poll_cloud_agent(&rig.poll_deps, &agent_id).await.expect("dispatch");
        sqlx::query(r#"UPDATE bots SET "archivedAt" = now() WHERE id = $1"#)
            .bind(&fx.bot)
            .execute(&pool)
            .await
            .unwrap();
        poll_cloud_agent(&rig.poll_deps, &agent_id).await.expect("poll abandoned");
        let row = agent_row(&pool, &agent_id).await.expect("row");
        assert_eq!(row.get::<String, _>("status"), "cancelled");
        assert!(wake_prompts(&pool).await.is_empty(), "detached rows never wake");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn rejected_key_retries_and_remote_gone_expires() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "keygone").await;
        let rig = rig(&pool);
        let launched = launch_agent(&pool, &rig, &fx, "op-k1").await;
        let agent_id = launched["id"].as_str().expect("id").to_owned();
        poll_cloud_agent(&rig.poll_deps, &agent_id).await.expect("dispatch");

        rig.provider.set_api_key("rotated-key");
        poll_cloud_agent(&rig.poll_deps, &agent_id).await.expect("poll rejected key");
        let row = agent_row(&pool, &agent_id).await.expect("row");
        assert_eq!(row.get::<String, _>("status"), "running", "credential failure retries");
        assert_eq!(row.get::<i32, _>("errorCount"), 1);
        assert!(row.get::<Option<chrono::NaiveDateTime>, _>("nextPollAt").is_some());

        rig.provider.set_api_key("fake-key");
        let remote_id = row.get::<Option<String>, _>("remoteId").expect("remote");
        rig.provider.remove_agent(&remote_id);
        poll_cloud_agent(&rig.poll_deps, &agent_id).await.expect("poll gone");
        let row = agent_row(&pool, &agent_id).await.expect("row");
        assert_eq!(row.get::<String, _>("status"), "failed");
        assert!(row.get::<Option<chrono::NaiveDateTime>, _>("nextPollAt").is_none());
        assert_eq!(wake_prompts(&pool).await.len(), 1);

        // Gone while a cancel was asked: cancelled.
        let launched = launch_agent(&pool, &rig, &fx, "op-k2").await;
        let cancelled_id = launched["id"].as_str().expect("id").to_owned();
        poll_cloud_agent(&rig.poll_deps, &cancelled_id).await.expect("dispatch");
        let scope = make_scope(&fx, &fx.user.clone(), &fx.space.clone(), true, false);
        call_tool(
            &pool,
            &rig,
            scope,
            "cloud_agent_cancel",
            json!({ "id": cancelled_id.clone() }),
            "op-k2c",
        )
        .await
        .expect("cancel");
        let remote2 = agent_row(&pool, &cancelled_id)
            .await
            .expect("row")
            .get::<Option<String>, _>("remoteId")
            .expect("remote");
        rig.provider.remove_agent(&remote2);
        poll_cloud_agent(&rig.poll_deps, &cancelled_id).await.expect("poll gone cancelled");
        let row = agent_row(&pool, &cancelled_id).await.expect("row");
        assert_eq!(row.get::<String, _>("status"), "cancelled");
        assert!(!row.get::<bool, _>("cancelRequested"));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn lost_launch_response_recovers_without_duplicate() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "lostlaunch").await;
        let rig = rig(&pool);
        let launched = launch_agent(&pool, &rig, &fx, "op-l1").await;
        let agent_id = launched["id"].as_str().expect("id").to_owned();

        rig.provider.set_lose_next_launch_response();
        poll_cloud_agent(&rig.poll_deps, &agent_id).await.expect("poll loses response");
        let row = agent_row(&pool, &agent_id).await.expect("row");
        assert!(row.get::<Option<String>, _>("remoteId").is_none());
        assert!(row.get::<bool, _>("launchDispatched"));
        assert_eq!(rig.provider.agent_count(), 1, "the create did land");

        poll_cloud_agent(&rig.poll_deps, &agent_id).await.expect("poll recovers");
        let row = agent_row(&pool, &agent_id).await.expect("row");
        assert!(row.get::<Option<String>, _>("remoteId").is_some());
        assert_eq!(rig.provider.agent_count(), 1, "no duplicate remote agent");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn definitive_create_rejection_fails_terminal() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "reject").await;
        let rig = rig(&pool);
        let launched = launch_agent(&pool, &rig, &fx, "op-d1").await;
        let agent_id = launched["id"].as_str().expect("id").to_owned();
        rig.provider.set_fail_next_request(400);
        poll_cloud_agent(&rig.poll_deps, &agent_id).await.expect("poll");
        let row = agent_row(&pool, &agent_id).await.expect("row");
        assert_eq!(row.get::<String, _>("status"), "failed");
        assert_eq!(row.get::<Value, _>("launchRequest"), json!({}));
        assert_eq!(rig.provider.agent_count(), 0);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn prepare_refusal_writes_no_effect_or_agent() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "prepare").await;
        let rig = rig(&pool);
        let scope = make_scope(&fx, &fx.user.clone(), &fx.space.clone(), true, false);
        let (ctx, registry) = make_ctx(&pool, &rig, scope).await;
        let executor = Arc::new(RunToolExecutor::new(
            Arc::clone(&ctx),
            registry,
            Arc::new(Occurrences::new()),
            Arc::new(NoPersonGate),
        ));
        let bad = call(
            "cloud_agent_launch",
            json!({ "prompt": "", "env": { "TOKEN": "x" } }),
            "",
        );
        let error = executor.execute(bad).await.expect_err("refused");
        match &error {
            ToolError::Refused { code, message } => {
                assert_eq!(*code, "invalid_cloud_agent_arguments");
                assert_eq!(
                    *message,
                    "Invalid cloud agent arguments. Raw environment variables are not supported."
                );
            }
            other => panic!("expected refusal, got {other:?}"),
        }
        let effects: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM external_effects WHERE \"runId\" = $1",
        )
        .bind(&fx.run_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(effects, 0, "refused arguments are not stored");
        assert_eq!(agent_count(&pool).await, 0);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn unconfigured_launch_refused_and_cleanup_status_reads() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "unconf").await;
        let rig = rig(&pool);
        // No deployment connection on this rig's deps:
        // rebuild a context whose deps carry none.
        let unconfigured = CloudAgentPollDeps {
            pool: pool.clone(),
            ring: None,
            queue: Arc::new(PgJobQueue::new(pool.clone())),
            deployment: None,
            user_cloud_agents: None,
        };
        let bare = Rig {
            provider: rig.provider.clone(),
            connection: rig.connection.clone(),
            poll_deps: Arc::new(unconfigured),
        };
        let mut deps = ToolDeps::from_pool(pool.clone(), None);
        deps.cloud_agent = None;
        let scope = make_scope(&fx, &fx.user.clone(), &fx.space.clone(), false, true);
        let mut registrar = ToolRegistrar::default();
        cloud_agents::register(&mut registrar, &deps);
        let ctx = Arc::new(RunToolContext::new(
            deps,
            scope,
            AbortSignal::new(),
            std::collections::BTreeSet::new(),
        ));
        let registry = Registry::build(registrar, Arc::clone(&ctx))
            .await
            .expect("registry");
        let launch_spec = registry.spec("cloud_agent_launch").expect("spec");
        let error = (launch_spec.handler)(
            Arc::clone(&ctx),
            call("cloud_agent_launch", json!({ "prompt": "x" }), "op-u1"),
        )
        .await
        .expect_err("unconfigured");
        assert_eq!(
            failed_text(&error),
            "Cloud agents are not configured for this space."
        );

        // Cleanup: status still reads a person's own
        // (mcp:) agent with no deployment connection.
        let mut conn = pool.acquire().await.unwrap();
        let row = rakazo_db::cloud_agents::insert(
            &mut conn,
            &rakazo_db::cloud_agents::NewCloudAgent {
                operation_key: "op-mine",
                provider_key: "mcp:server-1",
                space_id: &fx.space,
                user_id: &fx.user,
                bot_id: &fx.bot,
                thread_id: &fx.thread,
                title: "Mine",
                launch_request: &json!({ "prompt": "x" }),
            },
        )
        .await
        .unwrap();
        let read = call_tool(
            &pool,
            &bare,
            make_scope(&fx, &fx.user.clone(), &fx.space.clone(), false, true),
            "cloud_agent_status",
            json!({ "id": row.id.clone() }),
            "op-u2",
        )
        .await
        .expect("cleanup status");
        assert_eq!(read["id"], row.id);
        assert_eq!(read["title"], "Mine");
    })
    .await;
}
