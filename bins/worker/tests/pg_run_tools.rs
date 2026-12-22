//! TOOL-1 gated PG acceptance: the per-run tool registry
//! and executor pipeline — recording, gate refusal, claim,
//! replay, uncertain settlement, refusals, taint, secrets,
//! batch order, and keys. (Plan cases 1–22, with 15 adapted
//! to concurrent begin/settle rounds and 21 to the lease
//! guard on a run without a canonical row.)

use std::collections::{BTreeSet, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgPool;

use rakazo_adapters::types::{AbortSignal, BoxFuture};
use rakazo_worker::run_tools::context::{RunLease, RunScope, RunSource, RunToolContext, RunToolScope, ToolDeps};
use rakazo_worker::run_tools::execute::{CallGate, Decision, NoPersonGate, RunToolExecutor, uncertain_result};
use rakazo_worker::run_tools::occurrence::{Occurrences, effect_key, js_number, stable_json_utf16};
use rakazo_worker::run_tools::probe;
use rakazo_worker::run_tools::registry::{Registry, ToolRegistrar, ToolSpec};
use rakazo_db::external_effects::EffectRow;
use rakazo_worker::run_tools::reply::{PreparedCall, ToolCall, ToolError, ToolReply};

fn refused_parts(error: &ToolError) -> (&'static str, &str) {
    match error {
        ToolError::Refused { code, message } => (code, message),
        other => panic!("expected refusal, got {other:?}"),
    }
}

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
    fx
}

fn scope(fx: &Fx) -> RunToolScope {
    RunToolScope {
        run: RunScope {
            run_id: fx.run_id.clone(),
            task_id: Some(fx.task.clone()),
            attempt_id: None,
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
        lease: Some(RunLease { owner: "worker-test".to_owned(), fence: 7, copy_fence: 1 }),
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

async fn make_executor(
    pool: &PgPool,
    fx: &Fx,
    register: fn(&mut ToolRegistrar, &ToolDeps),
    gate: Arc<dyn CallGate>,
) -> (Arc<RunToolExecutor>, Arc<RunToolContext>) {
    let deps = ToolDeps::from_pool(pool.clone(), None);
    let mut registrar = ToolRegistrar::default();
    probe::register(&mut registrar, &deps);
    register(&mut registrar, &deps);
    let ctx = Arc::new(RunToolContext::new(
        deps,
        scope(fx),
        AbortSignal::new(),
        BTreeSet::new(),
    ));
    let registry = Registry::build(registrar, Arc::clone(&ctx)).await.expect("registry builds");
    ctx.set_offered(registry.offered.clone());
    let executor = Arc::new(RunToolExecutor::new(
        Arc::clone(&ctx),
        Arc::new(registry),
        Arc::new(Occurrences::new()),
        gate,
    ));
    (executor, ctx)
}

fn no_gate() -> Arc<dyn CallGate> {
    Arc::new(NoPersonGate)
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

async fn effect_rows(pool: &PgPool, run_id: &str) -> Vec<Value> {
    sqlx::query(
        r#"SELECT id, kind, status, "idempotencyKey" AS key, result, request
           FROM external_effects WHERE "runId" = $1 ORDER BY "createdAt", id"#,
    )
    .bind(run_id)
    .fetch_all(pool)
    .await
    .unwrap()
    .into_iter()
    .map(|row| {
        use sqlx::Row;
        json!({
            "id": row.get::<String, _>("id"),
            "kind": row.get::<String, _>("kind"),
            "status": row.get::<String, _>("status"),
            "key": row.get::<String, _>("key"),
            "result": row.get::<Option<Value>, _>("result"),
            "request": row.get::<Value, _>("request"),
        })
    })
    .collect()
}

async fn audit_rows(pool: &PgPool, run_id: &str) -> Vec<Value> {
    sqlx::query(
        r#"SELECT action, outcome, "actorType" AS actor_type, metadata
           FROM audit_events WHERE "runId" = $1 ORDER BY "createdAt", id"#,
    )
    .bind(run_id)
    .fetch_all(pool)
    .await
    .unwrap()
    .into_iter()
    .map(|row| {
        use sqlx::Row;
        json!({
            "action": row.get::<String, _>("action"),
            "outcome": row.get::<String, _>("outcome"),
            "actorType": row.get::<String, _>("actor_type"),
            "metadata": row.get::<Value, _>("metadata"),
        })
    })
    .collect()
}

#[allow(dead_code)]
fn effect_tool(name: &'static str, counter: Arc<AtomicUsize>) -> ToolSpec {
    ToolSpec::effect(
        name,
        "counting tool",
        Arc::new(move |_ctx, _call| {
            let counter = Arc::clone(&counter);
            Box::pin(async move {
                let count = counter.fetch_add(1, Ordering::SeqCst) + 1;
                Ok(ToolReply::new(json!({ "count": count })))
            })
        }),
    )
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_tools_read_only_and_effect_rows() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        probe::reset();
        let fx = seed(&pool, "rows").await;
        let (executor, _ctx) = make_executor(&pool, &fx, |_, _| {}, no_gate()).await;

        // Case 1: read-only tool, no effect row, no audit row.
        let out = executor
            .execute(call("probe_read", json!({ "value": "hi" })))
            .await
            .unwrap();
        assert_eq!(out.value, json!({ "echo": { "value": "hi" } }));
        assert!(effect_rows(&pool, &fx.run_id).await.is_empty(), "read-only writes no row");
        assert!(audit_rows(&pool, &fx.run_id).await.is_empty(), "read-only writes no audit");

        // Case 2: effect tool completes with its result stored and one audit row.
        let out = executor
            .execute(call("probe_effect", json!({ "value": "hi" })))
            .await
            .unwrap();
        assert_eq!(out.value, json!({ "count": 1 }));
        let rows = effect_rows(&pool, &fx.run_id).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["status"], "completed");
        assert_eq!(rows[0]["result"], json!({ "count": 1 }));
        let audits = audit_rows(&pool, &fx.run_id).await;
        assert_eq!(audits.len(), 1);
        assert_eq!(audits[0]["action"], "tool.call");
        assert_eq!(audits[0]["outcome"], "success");
        assert_eq!(audits[0]["actorType"], "bot");
        assert_eq!(audits[0]["metadata"]["autoApproved"], true);
        assert!(audits[0]["metadata"]["effectId"].as_str().is_some_and(|id| !id.is_empty()));

        // Case 3: an identical second call gets the :1 key.
        let out = executor
            .execute(call("probe_effect", json!({ "value": "hi" })))
            .await
            .unwrap();
        assert_eq!(out.value, json!({ "count": 2 }));
        let rows = effect_rows(&pool, &fx.run_id).await;
        assert_eq!(rows.len(), 2);
        let first = rows[0]["key"].as_str().unwrap();
        let second = rows[1]["key"].as_str().unwrap();
        assert_eq!(second, format!("{first}:1"));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_tools_replay_and_executing_leftover() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        probe::reset();
        let fx = seed(&pool, "replay").await;
        let (executor, _ctx) = make_executor(&pool, &fx, |_, _| {}, no_gate()).await;
        let out = executor
            .execute(call("probe_effect", json!({ "value": "hi" })))
            .await
            .unwrap();
        assert_eq!(out.value, json!({ "count": 1 }));

        // Case 4: a fresh attempt (new executor and occurrences)
        // replays the stored result; the handler counter stays 1
        // and an effect.reconciled event lands.
        let (executor2, _ctx2) = make_executor(&pool, &fx, |_, _| {}, no_gate()).await;
        let out = executor2
            .execute(call("probe_effect", json!({ "value": "hi" })))
            .await
            .unwrap();
        assert_eq!(out.value, json!({ "count": 1 }), "stored result replayed");
        assert_eq!(probe::EFFECT_CALLS.load(Ordering::SeqCst), 1, "handler did not run again");
        let reconciled: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM events WHERE type = 'effect.reconciled' AND "threadId" = $1"#,
        )
        .bind(&fx.thread)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(reconciled, 1);

        // Case 5: a row left executing settles uncertain and
        // never replays the handler.
        let stale = call("probe_effect", json!({ "value": "stale" }));
        let (_digest, base) = effect_key(&fx.run_id, "probe_effect", &stale.args).unwrap();
        sqlx::query(
            r#"INSERT INTO external_effects (id, "spaceId", "runId", kind, "idempotencyKey", status, request, result, "updatedAt")
               VALUES ('effect_stale_1', $1, $2, 'probe_effect', $3, 'executing', $4::jsonb, NULL, now())"#,
        )
        .bind(&fx.space).bind(&fx.run_id).bind(&base).bind(stale.args.to_string())
        .execute(&pool).await.unwrap();
        let (executor3, _ctx3) = make_executor(&pool, &fx, |_, _| {}, no_gate()).await;
        let out = executor3.execute(stale).await.unwrap();
        assert_eq!(out.value["uncertain"], true);
        let expected = uncertain_result("probe_effect", &json!({ "value": "stale" }));
        assert_eq!(out.value, expected);
        assert_eq!(probe::EFFECT_CALLS.load(Ordering::SeqCst), 1, "interrupted call not replayed");
        let rows = effect_rows(&pool, &fx.run_id).await;
        let stale_row = rows.iter().find(|r| r["key"] == base).expect("stale row");
        assert_eq!(stale_row["status"], "uncertain");
        assert_eq!(stale_row["result"], expected);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_tools_failure_stored_and_race_runs_once() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "fail").await;
        let counter = Arc::new(AtomicUsize::new(0));
        fn register_fail(registrar: &mut ToolRegistrar, _deps: &ToolDeps) {
            // The counter lives in the handler closure below via
            // a static-free path: use a dedicated tool whose
            // runs are observable through stored rows.
            registrar.tool(ToolSpec::effect(
                "probe_fail",
                "always fails",
                Arc::new(|_ctx, _call| {
                    Box::pin(async move { Err(ToolError::Failed("boom".to_owned())) })
                }),
            ));
        }
        let (executor, _ctx) = make_executor(&pool, &fx, register_fail, no_gate()).await;
        let out = executor
            .execute(call("probe_fail", json!({ "value": "x" })))
            .await
            .unwrap();
        assert_eq!(out.value, json!({ "error": "boom" }));
        let rows = effect_rows(&pool, &fx.run_id).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["status"], "completed", "a failed call is stored completed");
        assert_eq!(rows[0]["result"], json!({ "error": "boom" }));
        let audits = audit_rows(&pool, &fx.run_id).await;
        assert_eq!(audits.len(), 1);
        assert_eq!(audits[0]["outcome"], "failure");

        // Repeat under the same key returns the same failure
        // without running again (row count stays 1).
        let (executor2, _ctx2) = make_executor(&pool, &fx, register_fail, no_gate()).await;
        let out = executor2
            .execute(call("probe_fail", json!({ "value": "x" })))
            .await
            .unwrap();
        assert_eq!(out.value, json!({ "error": "boom" }));
        assert_eq!(effect_rows(&pool, &fx.run_id).await.len(), 1);

        // Case 7: two workers race one key; the handler runs once.
        let fx2 = seed(&pool, "race").await;
        let race_counter = Arc::clone(&counter);
        static RACE_RUNS: AtomicUsize = AtomicUsize::new(0);
        RACE_RUNS.store(0, Ordering::SeqCst);
        fn register_race(registrar: &mut ToolRegistrar, _deps: &ToolDeps) {
            registrar.tool(ToolSpec::effect(
                "probe_race",
                "races",
                Arc::new(|_ctx, _call| {
                    Box::pin(async move {
                        RACE_RUNS.fetch_add(1, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(150)).await;
                        Ok(ToolReply::new(json!({ "ran": true })))
                    })
                }),
            ));
        }
        let _ = race_counter;
        let (exec_a, _ca) = make_executor(&pool, &fx2, register_race, no_gate()).await;
        let (exec_b, _cb) = make_executor(&pool, &fx2, register_race, no_gate()).await;
        let args = json!({ "value": "same" });
        let (ra, rb) = tokio::join!(
            exec_a.execute(call("probe_race", args.clone())),
            exec_b.execute(call("probe_race", args)),
        );
        let rows = effect_rows(&pool, &fx2.run_id).await;
        assert_eq!(rows.len(), 1, "one row for the raced key: {rows:?} a={ra:?} b={rb:?}");
        assert_eq!(RACE_RUNS.load(Ordering::SeqCst), 1, "handler ran exactly once: a={ra:?} b={rb:?}");
        assert!(
            matches!(rows[0]["status"].as_str(), Some("completed" | "uncertain")),
            "raced row settles completed or uncertain (TS loser settles): {rows:?}"
        );
        assert!(ra.is_ok() && rb.is_ok(), "both calls answer: a={ra:?} b={rb:?}");
    })
    .await;
}

/// A gate that moves the lease between record and claim.
struct LeaseFlipGate {
    pool: PgPool,
    run_id: String,
}

impl CallGate for LeaseFlipGate {
    fn decide<'a>(
        &'a self,
        _ctx: Arc<RunToolContext>,
        _prepared: &'a PreparedCall,
        _row: Option<&'a EffectRow>,
        _execution_id: &'a str,
    ) -> BoxFuture<'a, Decision> {
        Box::pin(async move {
            sqlx::query(r#"UPDATE runs SET "leaseOwner" = 'someone-else' WHERE id = $1"#)
                .bind(&self.run_id)
                .execute(&self.pool)
                .await
                .unwrap();
            Decision::Run { reviewed: false }
        })
    }

    fn needs_person(
        &self,
        _ctx: &RunToolContext,
        _prepared: &PreparedCall,
        _spec: &ToolSpec,
        _execution_id: &str,
    ) -> bool {
        false
    }
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_tools_lease_refusals_and_schema() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        probe::reset();

        // Case 8: lease taken between record and claim.
        let fx = seed(&pool, "lease").await;
        let counter = Arc::new(AtomicUsize::new(0));
        let flip_counter = Arc::clone(&counter);
        fn register_flip(_registrar: &mut ToolRegistrar, _deps: &ToolDeps) {}
        let _ = (&register_flip, &flip_counter);
        let flip_gate: Arc<dyn CallGate> = Arc::new(LeaseFlipGate {
            pool: pool.clone(),
            run_id: fx.run_id.clone(),
        });
        fn register_counted(registrar: &mut ToolRegistrar, _deps: &ToolDeps) {
            registrar.tool(ToolSpec::effect(
                "probe_counted",
                "counted",
                Arc::new(|_ctx, _call| {
                    Box::pin(async move {
                        Ok(ToolReply::new(json!({ "ran": true })))
                    })
                }),
            ));
        }
        let (executor, _ctx) = make_executor(&pool, &fx, register_counted, flip_gate).await;
        let result = executor.execute(call("probe_counted", json!({}))).await;
        assert!(
            matches!(result, Err(ToolError::RunLost)),
            "lease moved before claim: {result:?}"
        );
        let rows = effect_rows(&pool, &fx.run_id).await;
        assert_eq!(rows.len(), 1, "row recorded before the flip");
        assert_eq!(rows[0]["status"], "intended", "never claimed, handler never ran");

        // Case 10: refusals with exact codes and texts, no rows.
        let fx2 = seed(&pool, "refuse").await;
        let (executor2, ctx2) = make_executor(&pool, &fx2, |_, _| {}, no_gate()).await;
        let unknown = executor2.execute(call("nope_tool", json!({}))).await.unwrap_err();
        assert_eq!(refused_parts(&unknown), ("tool_not_offered", "nope_tool is not available in this run."));
        ctx2.state.hand_off();
        let handed = executor2.execute(call("probe_effect", json!({}))).await.unwrap_err();
        assert_eq!(refused_parts(&handed).0, "stage_handed_off");
        assert_eq!(refused_parts(&handed).1, "This stage was handed off. End the turn without more tool calls.");

        // Disabled tool (fresh context so hand-off is clear).
        let (executor3, ctx3) = make_executor(&pool, &fx2, |_, _| {}, no_gate()).await;
        let mut scope3 = scope(&fx2);
        scope3.disabled_tools.insert("probe_effect".to_owned());
        let _ = &scope3;
        drop(ctx3);
        drop(executor3);
        // The disabled set travels on the scope the context was
        // built from; rebuild through the public constructor.
        let deps = ToolDeps::from_pool(pool.clone(), None);
        let mut registrar = ToolRegistrar::default();
        probe::register(&mut registrar, &deps);
        let ctx_disabled = Arc::new(RunToolContext::new(deps, scope3, AbortSignal::new(), BTreeSet::new()));
        let registry = Registry::build(registrar, Arc::clone(&ctx_disabled)).await.unwrap();
        ctx_disabled.set_offered(registry.offered.clone());
        let executor_disabled = Arc::new(RunToolExecutor::new(
            Arc::clone(&ctx_disabled),
            Arc::new(registry),
            Arc::new(Occurrences::new()),
            no_gate(),
        ));
        let disabled = executor_disabled
            .execute(call("probe_effect", json!({ "value": "x" })))
            .await
            .unwrap_err();
        assert_eq!(refused_parts(&disabled), ("tool_disabled", "This tool is disabled for this bot."));
        assert!(
            effect_rows(&pool, &fx2.run_id).await.iter().all(|r| r["kind"] != "probe_effect"),
            "refusals write no rows"
        );

        // Case 11: invalid arguments, exact prefix, no value, no row.
        let (executor_plain, _ctx_plain) = make_executor(&pool, &fx2, |_, _| {}, no_gate()).await;
        let invalid = executor_plain
            .execute(call("probe_effect", json!({ "value": 42 })))
            .await
            .unwrap_err();
        match &invalid {
            ToolError::Failed(message) => {
                assert!(message.starts_with("Tool arguments are invalid: input.value: expected string"), "{message}");
                assert!(!message.contains("42"), "no value in the error: {message}");
            }
            other => panic!("expected schema failure, got {other:?}"),
        }
        assert!(effect_rows(&pool, &fx2.run_id).await.is_empty());

        // Case 14: begin_write refuses former member, paused
        // space, wrong fence.
        let fx3 = seed(&pool, "member").await;
        let (_e, ctx_member) = make_executor(&pool, &fx3, |_, _| {}, no_gate()).await;
        sqlx::query(r#"DELETE FROM space_members WHERE "spaceId" = $1"#)
            .bind(&fx3.space).execute(&pool).await.unwrap();
        assert!(matches!(ctx_member.begin_write().await, Err(ToolError::RunLost)));

        let fx4 = seed(&pool, "paused").await;
        let (_e4, ctx_paused) = make_executor(&pool, &fx4, |_, _| {}, no_gate()).await;
        sqlx::query(r#"UPDATE spaces SET "pausedAt" = now() WHERE id = $1"#)
            .bind(&fx4.space).execute(&pool).await.unwrap();
        assert!(matches!(ctx_paused.begin_write().await, Err(ToolError::RunLost)));

        let fx5 = seed(&pool, "fence").await;
        let (_e5, ctx_fence) = make_executor(&pool, &fx5, |_, _| {}, no_gate()).await;
        sqlx::query(r#"UPDATE runs SET "leaseFence" = 99 WHERE id = $1"#)
            .bind(&fx5.run_id).execute(&pool).await.unwrap();
        assert!(matches!(ctx_fence.begin_write().await, Err(ToolError::RunLost)));

        // Case 15 (adapted): begin_thread_write rounds against
        // concurrent run-row updates never deadlock.
        let fx6 = seed(&pool, "rounds").await;
        let (_e6, ctx_rounds) = make_executor(&pool, &fx6, |_, _| {}, no_gate()).await;
        for _round in 0..10 {
            let writer = Arc::clone(&ctx_rounds);
            let thread_id = fx6.thread.clone();
            let pool2 = pool.clone();
            let run_id = fx6.run_id.clone();
            let (a, b) = tokio::join!(
                async move {
                    let mut tx = writer.begin_thread_write(&thread_id).await?;
                    sqlx::query("SELECT 1").execute(&mut *tx).await.map_err(|_| ToolError::Storage)?;
                    tx.commit().await.map_err(|_| ToolError::Storage)?;
                    Ok::<(), ToolError>(())
                },
                async move {
                    sqlx::query(r#"UPDATE runs SET "updatedAt" = now() WHERE id = $1"#)
                        .bind(&run_id)
                        .execute(&pool2)
                        .await
                        .map_err(|_| ToolError::Storage)?;
                    Ok::<(), ToolError>(())
                },
            );
            a.unwrap();
            b.unwrap();
        }
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_tools_gate_refusal_and_other_run_key() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        // Case 12: an approval-required tool is refused by the
        // default gate; the row is denied and the handler never runs.
        let fx = seed(&pool, "gate").await;
        let sent = Arc::new(AtomicUsize::new(0));
        let sent2 = Arc::clone(&sent);
        fn register_send(registrar: &mut ToolRegistrar, _deps: &ToolDeps) {
            // Counter observed through the stored rows instead:
            // the handler below cannot run under the gate.
            registrar.tool(ToolSpec::effect(
                "send_email",
                "send mail",
                Arc::new(|_ctx, _call| {
                    Box::pin(async move { Ok(ToolReply::new(json!({ "sent": true }))) })
                }),
            ));
        }
        let _ = &sent2;
        let (executor, _ctx) = make_executor(&pool, &fx, register_send, no_gate()).await;
        let out = executor
            .execute(call("send_email", json!({ "to": "a@b.c" })))
            .await
            .unwrap();
        assert_eq!(
            out.value,
            json!({ "error": "send_email needs the owner's approval, which is not available yet." })
        );
        let rows = effect_rows(&pool, &fx.run_id).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["status"], "denied");
        assert_eq!(rows[0]["result"], json!({ "refused": "unavailable" }));
        let audits = audit_rows(&pool, &fx.run_id).await;
        assert_eq!(audits.len(), 1);
        assert_eq!(audits[0]["outcome"], "denied");
        assert_eq!(audits[0]["metadata"]["reason"], "approval_unavailable");

        // Case 13: a key belonging to another run fails the
        // call and leaves the other row unchanged.
        let fx2 = seed(&pool, "other").await;
        let args = json!({ "value": "x" });
        let (_digest, key) = effect_key(&fx2.run_id, "probe_effect", &args).unwrap();
        sqlx::query(
            r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId", status, trigger, "leaseOwner", "leaseFence", "createdAt", "updatedAt")
               VALUES ('run_someone_else', $1, $2, $3, $4, $5, 'running', 'user', 'worker-test', 7, now(), now())"#,
        )
        .bind(&fx2.space).bind(&fx2.bot).bind(&fx2.thread).bind(&fx2.task).bind(&fx2.user)
        .execute(&pool).await.unwrap();
        sqlx::query(
            r#"INSERT INTO external_effects (id, "spaceId", "runId", kind, "idempotencyKey", status, request, "updatedAt")
               VALUES ('effect_other_1', $1, 'run_someone_else', 'probe_effect', $2, 'intended', $3::jsonb, now())"#,
        )
        .bind(&fx2.space).bind(&key).bind(args.to_string())
        .execute(&pool).await.unwrap();
        let (executor2, _ctx2) = make_executor(&pool, &fx2, |_, _| {}, no_gate()).await;
        let failed = executor2.execute(call("probe_effect", args.clone())).await.unwrap_err();
        assert!(matches!(&failed, ToolError::Failed(message) if message == "Stored tool execution does not belong to this run."), "{failed:?}");
        let status: String = sqlx::query_scalar("SELECT status FROM external_effects WHERE id = 'effect_other_1'")
            .fetch_one(&pool).await.unwrap();
        assert_eq!(status, "intended", "the other row is unchanged");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_tools_cancel_during_handler() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        // Case 9: the run is cancelled (lease moved) while a
        // handler runs; nothing more is written and the row
        // stays executing.
        let fx = seed(&pool, "cancel").await;
        let started = Arc::new(AtomicUsize::new(0));
        fn register_slow(registrar: &mut ToolRegistrar, _deps: &ToolDeps) {
            registrar.tool(ToolSpec::effect(
                "probe_slow",
                "slow",
                Arc::new(|ctx, _call| {
                    Box::pin(async move {
                        while !ctx.signal.is_aborted() {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                        Ok(ToolReply::new(json!({ "done": true })))
                    })
                }),
            ));
        }
        let _ = &started;
        let (executor, ctx) = make_executor(&pool, &fx, register_slow, no_gate()).await;
        let running = {
            let executor = Arc::clone(&executor);
            tokio::spawn(async move { executor.execute(call("probe_slow", json!({}))).await })
        };
        // Wait until the handler is claimed, then move the lease.
        for _ in 0..100 {
            let rows = effect_rows(&pool, &fx.run_id).await;
            if rows.iter().any(|r| r["status"] == "executing") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        sqlx::query(r#"UPDATE runs SET "leaseOwner" = 'takeover' WHERE id = $1"#)
            .bind(&fx.run_id).execute(&pool).await.unwrap();
        ctx.signal.abort();
        let outcome = tokio::time::timeout(Duration::from_secs(10), running)
            .await
            .expect("executor finishes")
            .expect("task joins");
        // The store step could not land under the moved lease:
        // the model gets the uncertain text (or RunLost), and
        // the row was never completed by the old attempt.
        match &outcome {
            Ok(out) => assert_eq!(out.value["uncertain"], true, "uncertain after lost store: {out:?}"),
            Err(ToolError::RunLost) => {}
            other => panic!("unexpected outcome {other:?}"),
        }
        let rows = effect_rows(&pool, &fx.run_id).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["status"], "executing", "old attempt wrote no completion");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_tools_taint_secrets_and_batch_order() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        probe::reset();
        // Case 16: a tainting tool taints even when it fails; a
        // refused call does not.
        let fx = seed(&pool, "taint").await;
        fn register_fail2(registrar: &mut ToolRegistrar, _deps: &ToolDeps) {
            registrar.tool(ToolSpec::effect(
                "probe_fail",
                "always fails",
                Arc::new(|_ctx, _call| {
                    Box::pin(async move { Err(ToolError::Failed("boom".to_owned())) })
                }),
            ));
        }
        let (executor, ctx) = make_executor(&pool, &fx, register_fail2, no_gate()).await;
        let _ = executor.execute(call("nope_tool", json!({}))).await;
        assert!(!ctx.state.is_tainted(), "refused call does not taint");
        let _ = executor.execute(call("probe_fail", json!({}))).await.unwrap();
        assert!(ctx.state.is_tainted(), "failed tainting tool taints");

        // Case 17: secrets redact through the context; nothing
        // secret reaches the audit metadata.
        let fx2 = seed(&pool, "secret").await;
        let (executor2, ctx2) = make_executor(&pool, &fx2, |_, _| {}, no_gate()).await;
        ctx2.add_secrets(vec!["hunter2-secret-value".to_owned()]);
        let out = executor2
            .execute(call("probe_effect", json!({ "value": "hunter2-secret-value" })))
            .await
            .unwrap();
        assert_eq!(out.value, json!({ "count": 1 }));
        assert_eq!(ctx2.redact("leaked hunter2-secret-value here"), "leaked [redacted] here");
        let audits = audit_rows(&pool, &fx2.run_id).await;
        assert_eq!(audits.len(), 1);
        let metadata_text = audits[0]["metadata"].to_string();
        assert!(!metadata_text.contains("hunter2"), "no secret in audit metadata: {metadata_text}");

        // Case 18: parallel calls overlap; a sequential call
        // waits for the calls before it and blocks the ones
        // after; results keep call order.
        let fx3 = seed(&pool, "batch").await;
        let stamps: Arc<Mutex<Vec<(String, Instant)>>> = Arc::new(Mutex::new(Vec::new()));
        let stamps2 = Arc::clone(&stamps);
        fn register_batch(_registrar: &mut ToolRegistrar, _deps: &ToolDeps) {}
        let _ = register_batch;
        let mut registrar = ToolRegistrar::default();
        let deps = ToolDeps::from_pool(pool.clone(), None);
        for (name, order, delay_ms) in [
            ("batch_a", rakazo_worker::run_tools::registry::ToolOrder::Parallel, 250u64),
            ("batch_seq", rakazo_worker::run_tools::registry::ToolOrder::Sequential, 10),
            ("batch_b", rakazo_worker::run_tools::registry::ToolOrder::Parallel, 250),
        ] {
            let stamps = Arc::clone(&stamps2);
            let mut spec = ToolSpec::effect(
                name,
                "batch probe",
                Arc::new(move |_ctx, _call| {
                    let stamps = Arc::clone(&stamps);
                    Box::pin(async move {
                        stamps.lock().unwrap().push((name.to_owned(), Instant::now()));
                        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                        Ok(ToolReply::new(json!({ "name": name })))
                    })
                }),
            );
            spec.order = order;
            registrar.tool(spec);
        }
        let ctx3 = Arc::new(RunToolContext::new(deps, scope(&fx3), AbortSignal::new(), BTreeSet::new()));
        let registry = Registry::build(registrar, Arc::clone(&ctx3)).await.unwrap();
        ctx3.set_offered(registry.offered.clone());
        let executor3 = Arc::new(RunToolExecutor::new(
            ctx3,
            Arc::new(registry),
            Arc::new(Occurrences::new()),
            no_gate(),
        ));
        let started_at = Instant::now();
        let results = executor3
            .execute_batch(vec![
                call("batch_a", json!({})),
                call("batch_seq", json!({})),
                call("batch_b", json!({})),
            ])
            .await;
        let names: Vec<Value> = results
            .iter()
            .map(|r| r.as_ref().unwrap().value["name"].clone())
            .collect();
        assert_eq!(names, vec![json!("batch_a"), json!("batch_seq"), json!("batch_b")], "call order kept");
        let elapsed = started_at.elapsed();
        assert!(elapsed >= Duration::from_millis(500), "sequential barrier serializes: {elapsed:?}");
        let order: Vec<String> = stamps.lock().unwrap().iter().map(|(n, _)| n.clone()).collect();
        assert_eq!(order, vec!["batch_a", "batch_seq", "batch_b"], "start order respects the barrier");
    })
    .await;
}

/// Case 19: keys equal the ones computed from the rule —
/// the expected stable JSON strings are written out here
/// and hashed independently of the implementation.
#[test]
fn tool_keys_match_handwritten_stable_json() {
    let cases: Vec<(Value, &str)> = vec![
        (json!({}), "{}"),
        (json!({"a": 1}), "{\"a\":1}"),
        (json!({"b": 2, "a": 1}), "{\"a\":1,\"b\":2}"),
        (json!({"x": 1.0}), "{\"x\":1}"),
        (json!({"x": 1e21}), "{\"x\":1e+21}"),
        (json!({"x": 0.0000001}), "{\"x\":1e-7}"),
        (json!({"arr": [1, "two", null, true]}), "{\"arr\":[1,\"two\",null,true]}"),
        (json!({"n": {"z": 1, "a": [3, 2, 1]}}), "{\"n\":{\"a\":[3,2,1],\"z\":1}}"),
        (
            json!({"\u{10000}": 1, "\u{e000}": 2}),
            "{\"\u{10000}\":1,\"\u{e000}\":2}",
        ),
        (
            json!({"t": "café", "e": -2.5}),
            "{\"e\":-2.5,\"t\":\"café\"}",
        ),
    ];
    assert_eq!(cases.len(), 10);
    for (args, stable) in cases {
        assert_eq!(stable_json_utf16(&args).unwrap(), stable, "stable form for {args}");
        let digest = Sha256::digest(stable.as_bytes());
        let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        let (got_digest, got_base) = effect_key("run-9", "tool_x", &args).unwrap();
        assert_eq!(got_digest, hex);
        assert_eq!(got_base, format!("run-9:tool_x:{hex}"));
    }
    assert_eq!(js_number(1e21).unwrap(), "1e+21");
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_tools_audit_failure_and_public_run() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        // Case 20: with the audit table gone, the tool result
        // is unchanged (the audit write swallows its failure).
        let fx = seed(&pool, "auditfail").await;
        sqlx::query(
            "CREATE FUNCTION fail_audit_insert() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'audit disabled'; END $$",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "CREATE TRIGGER fail_audit BEFORE INSERT ON audit_events FOR EACH ROW EXECUTE FUNCTION fail_audit_insert()",
        )
        .execute(&pool)
        .await
        .unwrap();
        let (executor, _ctx) = make_executor(&pool, &fx, |_, _| {}, no_gate()).await;
        let out = executor
            .execute(call("probe_effect", json!({ "value": "x" })))
            .await
            .unwrap();
        assert_eq!(out.value, json!({ "count": 1 }), "result unchanged by audit failure");
        let rows = effect_rows(&pool, &fx.run_id).await;
        assert_eq!(rows[0]["status"], "completed");

        // Case 21 (adapted): a run without a canonical row has
        // no lease to write under; effect calls answer RunLost
        // and write nothing (dispatch gives it an empty registry).
        let fx2 = seed(&pool, "public").await;
        let mut public_scope = scope(&fx2);
        public_scope.lease = None;
        public_scope.canonical = false;
        let deps = ToolDeps::from_pool(pool.clone(), None);
        let mut registrar = ToolRegistrar::default();
        probe::register(&mut registrar, &deps);
        let ctx = Arc::new(RunToolContext::new(deps, public_scope, AbortSignal::new(), BTreeSet::new()));
        let registry = Registry::build(registrar, Arc::clone(&ctx)).await.unwrap();
        ctx.set_offered(registry.offered.clone());
        let executor2 = Arc::new(RunToolExecutor::new(
            ctx,
            Arc::new(registry),
            Arc::new(Occurrences::new()),
            no_gate(),
        ));
        let result = executor2.execute(call("probe_effect", json!({ "value": "x" }))).await;
        assert!(matches!(result, Err(ToolError::RunLost)), "no lease, no write: {result:?}");
        assert!(effect_rows(&pool, &fx2.run_id).await.is_empty());
    })
    .await;
}
