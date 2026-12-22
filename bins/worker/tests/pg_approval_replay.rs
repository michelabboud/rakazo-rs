//! TOOL-5 step 6 gated PG acceptance: approved-effect
//! replay — FIFO order, stored arguments win, bound
//! and catalog route matching, continuation text.

use std::collections::{BTreeSet, HashSet};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use sqlx::PgPool;

use rakazo_adapters::types::AbortSignal;
use rakazo_db::external_effects::approved_for_run;
use rakazo_worker::run_tools::context::{
    RunLease, RunScope, RunSource, RunToolContext, RunToolScope, ToolDeps,
};
use rakazo_worker::run_tools::execute::{NoPersonGate, RunToolExecutor};
use rakazo_worker::run_tools::occurrence::Occurrences;
use rakazo_worker::run_tools::registry::{Registry, ToolRegistrar, ToolSpec};
use rakazo_worker::run_tools::replay::{APPROVED_ACTION_NOT_RUN_ERROR, ApprovedReplay, ApprovedReplays};
use rakazo_worker::run_tools::reply::{ToolCall, ToolReply};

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

fn scope(fx: &Fx) -> RunToolScope {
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

type CallLog = Arc<Mutex<Vec<(String, Value)>>>;

fn recording_spec(name: &'static str, log: &CallLog, route: Option<Value>) -> ToolSpec {
    let log = Arc::clone(log);
    let mut spec = ToolSpec::effect(
        name,
        "test tool",
        Arc::new(move |_ctx, call| {
            let log = Arc::clone(&log);
            Box::pin(async move {
                log.lock()
                    .unwrap()
                    .push((call.name.clone(), call.args.clone()));
                Ok(ToolReply::new(json!({"ok": true})))
            })
        }),
    );
    spec.route = route;
    spec
}

async fn make_executor(
    pool: &PgPool,
    fx: &Fx,
    specs: Vec<ToolSpec>,
) -> (Arc<RunToolExecutor>, Arc<RunToolContext>) {
    let deps = ToolDeps::from_pool(pool.clone(), None);
    let mut registrar = ToolRegistrar::default();
    for spec in specs {
        registrar.tool(spec);
    }
    let ctx = Arc::new(RunToolContext::new(
        deps,
        scope(fx),
        AbortSignal::new(),
        BTreeSet::new(),
    ));
    let registry = Registry::build(registrar, Arc::clone(&ctx))
        .await
        .expect("registry builds");
    ctx.set_offered(registry.offered.clone());
    let approved = approved_for_run(pool, &fx.run_id).await.unwrap();
    ctx.set_approved_replays(ApprovedReplays::new(
        approved
            .into_iter()
            .map(|effect| ApprovedReplay {
                kind: effect.kind,
                request: effect.request,
                idempotency_key: effect.idempotency_key,
            })
            .collect(),
    ));
    let executor = Arc::new(RunToolExecutor::new(
        Arc::clone(&ctx),
        Arc::new(registry),
        Arc::new(Occurrences::new()),
        Arc::new(NoPersonGate),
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

async fn seed_approved(
    pool: &PgPool,
    fx: &Fx,
    tag: &str,
    kind: &str,
    request: Value,
    created_secs_ago: i64,
) -> String {
    let id = format!("eff_{tag}_{}", nonce());
    let key = format!("{}:key:{tag}", fx.run_id);
    sqlx::query(
        r#"INSERT INTO external_effects
             (id, "spaceId", "runId", kind, "idempotencyKey", status, request, "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, 'approved', $6, now() - ($7 * interval '1 second'), now())"#,
    )
    .bind(&id)
    .bind(&fx.space)
    .bind(&fx.run_id)
    .bind(kind)
    .bind(&key)
    .bind(&request)
    .bind(created_secs_ago)
    .execute(pool)
    .await
    .unwrap();
    key
}

async fn effect_status(pool: &PgPool, run_id: &str, key: &str) -> String {
    sqlx::query_scalar(
        r#"SELECT status FROM external_effects WHERE "runId" = $1 AND "idempotencyKey" = $2"#,
    )
    .bind(run_id)
    .bind(key)
    .fetch_one(pool)
    .await
    .unwrap()
}

fn route_json(revision: i64) -> Value {
    json!({
        "connectorId": "mcp",
        "resourceId": "srv1",
        "toolName": "send",
        "resourceRevision": revision,
        "connectionId": "conn1",
    })
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_replay_loader_orders_by_created_at() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "loadorder").await;
        seed_approved(&pool, &fx, "second", "other_tool", json!({}), 10).await;
        seed_approved(&pool, &fx, "first", "send_email", json!({}), 100).await;
        let approved = approved_for_run(&pool, &fx.run_id).await.unwrap();
        let kinds: Vec<&str> = approved.iter().map(|e| e.kind.as_str()).collect();
        assert_eq!(kinds, vec!["send_email", "other_tool"]);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_replay_fifo_refusal() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "fifo").await;
        seed_approved(
            &pool,
            &fx,
            "fifo",
            "send_email",
            json!({"to": "stored@example.test", "body": "approved"}),
            0,
        )
        .await;
        let log: CallLog = Arc::new(Mutex::new(Vec::new()));
        let (executor, _ctx) = make_executor(
            &pool,
            &fx,
            vec![
                recording_spec("send_email", &log, None),
                recording_spec("other_tool", &log, None),
            ],
        )
        .await;
        let outcome = executor
            .execute(call("other_tool", json!({"x": 1})))
            .await
            .unwrap();
        assert_eq!(
            outcome.value["error"],
            "Approved request send_email must be replayed before other_tool."
        );
        assert!(log.lock().unwrap().is_empty(), "nothing ran");
        assert_eq!(
            executor.assert_approved_drained(),
            Err(APPROVED_ACTION_NOT_RUN_ERROR.to_owned())
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_replay_stored_args_win() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "storedargs").await;
        let key = seed_approved(
            &pool,
            &fx,
            "stored",
            "send_email",
            json!({"to": "stored@example.test", "body": "approved text"}),
            0,
        )
        .await;
        let log: CallLog = Arc::new(Mutex::new(Vec::new()));
        let (executor, _ctx) =
            make_executor(&pool, &fx, vec![recording_spec("send_email", &log, None)]).await;
        let outcome = executor
            .execute(call(
                "send_email",
                json!({"to": "model@example.test", "body": "rewritten"}),
            ))
            .await
            .unwrap();
        assert_eq!(outcome.value["ok"], true);
        let calls = log.lock().unwrap().clone();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "send_email");
        assert_eq!(calls[0].1["to"], "stored@example.test");
        assert_eq!(calls[0].1["body"], "approved text");
        assert_eq!(effect_status(&pool, &fx.run_id, &key).await, "completed");
        assert!(executor.assert_approved_drained().is_ok());
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_replay_bound_route_matches_renamed_tool() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "boundmatch").await;
        let route = route_json(3);
        let request = json!([
            "__rakazoCatalogTool",
            "direct",
            {"route": route, "args": {"to": "bound@example.test"}},
        ]);
        let key = seed_approved(&pool, &fx, "bound", "mail_send", request, 0).await;
        let log: CallLog = Arc::new(Mutex::new(Vec::new()));
        let (executor, _ctx) = make_executor(
            &pool,
            &fx,
            vec![recording_spec(
                "mail_send_v2",
                &log,
                Some(route_json(3)),
            )],
        )
        .await;
        let outcome = executor
            .execute(call("mail_send_v2", json!({"to": "junk@example.test"})))
            .await
            .unwrap();
        assert_eq!(outcome.value["ok"], true);
        let calls = log.lock().unwrap().clone();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].1["to"], "bound@example.test");
        assert_eq!(effect_status(&pool, &fx.run_id, &key).await, "completed");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_replay_bound_route_changed_refused() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "boundstale").await;
        let request = json!([
            "__rakazoCatalogTool",
            "direct",
            {"route": route_json(3), "args": {"to": "bound@example.test"}},
        ]);
        seed_approved(&pool, &fx, "boundstale", "mail_send", request, 0).await;
        let log: CallLog = Arc::new(Mutex::new(Vec::new()));
        // The connection revision moved: the live route
        // no longer matches the approved one.
        let (executor, _ctx) = make_executor(
            &pool,
            &fx,
            vec![recording_spec(
                "mail_send",
                &log,
                Some(route_json(4)),
            )],
        )
        .await;
        let outcome = executor
            .execute(call("mail_send", json!({"to": "bound@example.test"})))
            .await
            .unwrap();
        assert_eq!(
            outcome.value["error"],
            "Approved request mail_send was for a different connector resource."
        );
        assert!(log.lock().unwrap().is_empty());
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_replay_catalog_shrink_to_direct() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "catshrink").await;
        let request = json!([
            "__rakazoCatalogTool",
            "connectors_execute_tool",
            {"id": "srv1:send", "arguments": {"to": "inner@example.test"}},
        ]);
        let key = seed_approved(&pool, &fx, "cat", "connectors_execute_tool", request, 0).await;
        let log: CallLog = Arc::new(Mutex::new(Vec::new()));
        let route = json!({
            "connectorId": "mcp",
            "resourceId": "srv1",
            "toolName": "send",
        });
        let (executor, _ctx) = make_executor(
            &pool,
            &fx,
            vec![recording_spec("mail_send", &log, Some(route))],
        )
        .await;
        let outcome = executor
            .execute(call("mail_send", json!({"to": "junk@example.test"})))
            .await
            .unwrap();
        assert_eq!(outcome.value["ok"], true);
        let calls = log.lock().unwrap().clone();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].1["to"], "inner@example.test");
        assert_eq!(effect_status(&pool, &fx.run_id, &key).await, "completed");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_replay_continuation_text_lists_approved() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "continuation").await;
        seed_approved(
            &pool,
            &fx,
            "cont",
            "send_email",
            json!({"to": "listed@example.test", "body": "please send"}),
            0,
        )
        .await;
        let log: CallLog = Arc::new(Mutex::new(Vec::new()));
        let (executor, _ctx) =
            make_executor(&pool, &fx, vec![recording_spec("send_email", &log, None)]).await;
        let text = executor.approval_continuation_text().expect("continuation text");
        assert!(
            text.starts_with("Rakazo is resuming after the user approved"),
            "lead first: {text}"
        );
        assert!(
            text.contains("send_email: {")
                && text.contains("\"to\":\"listed@example.test\"")
                && text.contains("\"body\":\"please send\""),
            "listed request: {text}"
        );
        assert!(text.contains("Call each listed approved request exactly once"));
    })
    .await;
}
