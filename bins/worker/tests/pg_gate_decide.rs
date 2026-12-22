//! TOOL-5 step 3 gated PG acceptance: the person gate
//! through the executor — pause with card pending,
//! reviewer pass/flag, deny rules, repeat-denied,
//! pre-record URL refusal, already-waiting pause.

use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;

use serde_json::{Value, json};
use sqlx::PgPool;

use rakazo_adapters::tools_executor::{approval_pause_from_result, ask_info_from_result};
use rakazo_adapters::types::AbortSignal;
use rakazo_db::approval_settings::{
    AutoReviewPreference, AutoReviewUpdate, MemberScope, save_preference,
};
use rakazo_db::external_effects::EffectRow;
use rakazo_worker::run_tools::context::{
    RunLease, RunScope, RunSource, RunToolContext, RunToolScope, ToolDeps,
};
use rakazo_worker::run_tools::execute::{
    RunToolExecutor, build_pg_executor_plain as build_pg_executor,
};
use rakazo_worker::run_tools::gate::decide::{
    CallReviewer, PersonGate, PersonGateState, ReviewOutcome,
};
use rakazo_worker::run_tools::occurrence::Occurrences;
use rakazo_worker::run_tools::registry::{Registry, ToolRegistrar, ToolSpec};
use rakazo_worker::run_tools::reply::{Finish, PreparedCall, ToolCall};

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

fn shell_spec() -> ToolSpec {
    ToolSpec::effect(
        "send_email",
        "run a shell command",
        Arc::new(|_, _| {
            Box::pin(async {
                Ok(rakazo_worker::run_tools::reply::ToolReply::new(
                    json!({"ok": true}),
                ))
            })
        }),
    )
}

fn web_fetch_spec() -> ToolSpec {
    ToolSpec::read_only(
        "web_fetch",
        "fetch a page",
        Arc::new(|_, _| {
            Box::pin(async {
                Ok(rakazo_worker::run_tools::reply::ToolReply::new(
                    json!({"ok": true}),
                ))
            })
        }),
    )
}

async fn make_executor(
    pool: &PgPool,
    fx: &Fx,
    gate: PersonGate,
) -> (Arc<RunToolExecutor>, Arc<RunToolContext>) {
    let deps = ToolDeps::from_pool(pool.clone(), None);
    let mut registrar = ToolRegistrar::default();
    registrar.tool(web_fetch_spec());
    registrar.tool(shell_spec());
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
    let executor = Arc::new(RunToolExecutor::new(
        Arc::clone(&ctx),
        Arc::new(registry),
        Arc::new(Occurrences::new()),
        Arc::new(gate),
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

struct StubReviewer(ReviewOutcome);

impl CallReviewer for StubReviewer {
    fn review<'a>(
        &'a self,
        _ctx: Arc<RunToolContext>,
        _facts: &'a rakazo_worker::run_tools::gate::facts::CallFacts,
        _prepared: &'a PreparedCall,
    ) -> rakazo_adapters::types::BoxFuture<
        'a,
        Result<ReviewOutcome, rakazo_worker::run_tools::reply::ToolError>,
    > {
        let outcome = self.0.clone();
        Box::pin(async move { Ok(outcome) })
    }
}

async fn effect_count(pool: &PgPool, fx: &Fx) -> i64 {
    sqlx::query_scalar(r#"SELECT count(*) FROM external_effects WHERE "runId" = $1"#)
        .bind(&fx.run_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Auto mode with no reviewer: a gated effect pauses
/// with the approval result shape and a pending card;
/// the handler never runs.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_gate_pauses_with_card() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "gatepause").await;
        let (executor, ctx) = make_executor(&pool, &fx, PersonGate::new(None)).await;
        let c = call("send_email", json!({}));
        let execution_id = c.execution_id.clone();
        let outcome = executor.execute(c).await.unwrap();
        let pause = approval_pause_from_result(&outcome.value).expect("approval pause shape");
        assert_eq!(pause.0, "send_email");
        assert_eq!(pause.1, execution_id);
        assert_eq!(outcome.finish, Finish::Pause);
        let state: Arc<PersonGateState> = ctx.areas.get_or_init();
        let card = state.take_card(&execution_id).expect("card pending stored");
        assert_eq!(card.name, "send_email");
        assert!(card.facts.gated);
        // Row stays intended, handler never completed it.
        let status: String =
            sqlx::query_scalar(r#"SELECT status FROM external_effects WHERE id = $1"#)
                .bind(&card.row_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(status, "intended");
    })
    .await;
}

/// Reviewer pass runs; flagged pauses; Never mode runs
/// without review.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_gate_reviewer_and_never_mode() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "gaterev").await;
        let (executor, _ctx) = make_executor(
            &pool,
            &fx,
            PersonGate::new(Some(Arc::new(StubReviewer(ReviewOutcome::Pass)))),
        )
        .await;
        let outcome = executor
            .execute(call("send_email", json!({})))
            .await
            .unwrap();
        assert!(
            approval_pause_from_result(&outcome.value).is_none(),
            "pass runs: {}",
            outcome.value
        );

        let fx2 = seed(&pool, "gateflag").await;
        let (executor2, _ctx) = make_executor(
            &pool,
            &fx2,
            PersonGate::new(Some(Arc::new(StubReviewer(ReviewOutcome::Flagged {
                reason: "looks wrong".to_owned(),
            })))),
        )
        .await;
        let outcome = executor2
            .execute(call("send_email", json!({})))
            .await
            .unwrap();
        assert!(
            approval_pause_from_result(&outcome.value).is_some(),
            "flagged asks"
        );

        // Never mode: skip approvals.
        let fx3 = seed(&pool, "gatenever").await;
        let mut tx = pool.begin().await.unwrap();
        save_preference(
            &mut tx,
            &MemberScope {
                user_id: &fx3.user,
                space_id: &fx3.space,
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
        let flagging = PersonGate::new(Some(Arc::new(StubReviewer(ReviewOutcome::Flagged {
            reason: "would ask".to_owned(),
        }))));
        let (executor3, _ctx) = make_executor(&pool, &fx3, flagging).await;
        let outcome = executor3
            .execute(call("send_email", json!({})))
            .await
            .unwrap();
        assert!(
            approval_pause_from_result(&outcome.value).is_none(),
            "Never mode runs: {}",
            outcome.value
        );
    })
    .await;
}

/// Deny rule refuses with the blocked text; a repeat of
/// a denied action refuses without asking again.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_gate_deny_and_repeat() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "gatedeny").await;
        sqlx::query(
            r#"INSERT INTO user_action_approval_rules (id, "userId", effect, "matchKind", "matchValue", "createdAt")
               VALUES ($1, $2, 'deny', 'tool', 'send_email', now())"#,
        )
        .bind(format!("rule_{}", nonce()))
        .bind(&fx.user)
        .execute(&pool)
        .await
        .unwrap();
        let (executor, _ctx) = make_executor(&pool, &fx, PersonGate::new(None)).await;
        let outcome = executor.execute(call("send_email", json!({}))).await.unwrap();
        let error = outcome.value.get("error").and_then(Value::as_str).unwrap_or_default();
        assert!(error.contains("is blocked in this space"), "deny text: {error}");
        assert!(error.contains("send_email"), "deny names tool: {error}");

        // Repeat-denied: a denied row with no result.
        let fx2 = seed(&pool, "gaterepeat").await;
        sqlx::query(
            r#"INSERT INTO external_effects (id, "spaceId", "runId", kind, "idempotencyKey", status, request, result, "createdAt", "updatedAt")
               VALUES ($1, $2, $3, 'send_email', $4, 'denied', '{}'::jsonb, NULL, now(), now())"#,
        )
        .bind(format!("eff_denied_{}", nonce()))
        .bind(&fx2.space)
        .bind(&fx2.run_id)
        .bind(format!("key_denied_{}", nonce()))
        .execute(&pool)
        .await
        .unwrap();
        let (executor2, _ctx) = make_executor(&pool, &fx2, PersonGate::new(None)).await;
        let outcome = executor2.execute(call("send_email", json!({}))).await.unwrap();
        let error = outcome.value.get("error").and_then(Value::as_str).unwrap_or_default();
        assert!(error.contains("The user denied this action"), "repeat text: {error}");
        let refused_repeat: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM external_effects WHERE "runId" = $1 AND result = '{"refused":"repeat"}'::jsonb"#,
        )
        .bind(&fx2.run_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(refused_repeat, 1);
    })
    .await;
}

/// A bad fetch URL is refused in plan, before any row.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_gate_plan_refusal_no_row() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "gateurl").await;
        let (executor, _ctx) = make_executor(&pool, &fx, PersonGate::new(None)).await;
        let outcome = executor
            .execute(call("web_fetch", json!({"url": "ftp://example.com/x"})))
            .await
            .unwrap();
        let error = outcome
            .value
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or_default();
        assert!(error.contains("http(s) URL"), "url refusal: {error}");
        assert_eq!(effect_count(&pool, &fx).await, 0, "no row written");
    })
    .await;
}

/// A run that already waits pauses again with no card.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_gate_already_waiting() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "gatewait").await;
        sqlx::query(r#"UPDATE runs SET status = 'waiting_input' WHERE id = $1"#)
            .bind(&fx.run_id)
            .execute(&pool)
            .await
            .unwrap();
        // The intended row from the first pause already
        // exists under the base key.
        let (_, base_key) = rakazo_worker::run_tools::occurrence::effect_key(
            &fx.run_id,
            "send_email",
            &json!({}),
        )
        .expect("key computes");
        sqlx::query(
            r#"INSERT INTO external_effects (id, "spaceId", "runId", kind, "idempotencyKey", status, request, result, "createdAt", "updatedAt")
               VALUES ($1, $2, $3, 'send_email', $4, 'intended', '{}'::jsonb, NULL, now(), now())"#,
        )
        .bind(format!("eff_wait_{}", nonce()))
        .bind(&fx.space)
        .bind(&fx.run_id)
        .bind(&base_key)
        .execute(&pool)
        .await
        .unwrap();
        let (executor, ctx) = make_executor(&pool, &fx, PersonGate::new(None)).await;
        let c = call("send_email", json!({}));
        let execution_id = c.execution_id.clone();
        let outcome = executor.execute(c).await.unwrap();
        assert!(approval_pause_from_result(&outcome.value).is_some());
        let state: Arc<PersonGateState> = ctx.areas.get_or_init();
        assert!(state.take_card(&execution_id).is_none(), "no second card");
        let _row: Option<EffectRow> = None;
    })
    .await;
}

/// TOOL-5 step 8: the production builder installs the
/// person gate — its plan step (facts over the real
/// loaders) runs for the registered `ask_user` tool,
/// which still pauses as a question with no effect row.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_gate_installed_in_pg_executor() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "gateinstall").await;
        let executor = build_pg_executor(
            pool.clone(),
            &scope(&fx),
            None,
            AbortSignal::new(),
            None,
            None,
            None,
        )
        .await
        .expect("production executor builds");
        let catalog = executor.catalog();
        assert!(
            catalog.iter().any(|tool| tool.name == "ask_user"),
            "ask_user registered: {catalog:?}"
        );
        let ask_call = call(
            "ask_user",
            json!({
                "question": "Which draft should I send?",
                "options": ["Draft A", "Draft B"],
            }),
        );
        let outcome = executor.execute(ask_call).await.unwrap();
        let info = ask_info_from_result(&outcome.value).expect("ask pause result");
        assert_eq!(info.question, "Which draft should I send?");
        let effects: i64 =
            sqlx::query_scalar(r#"SELECT count(*) FROM external_effects WHERE "runId" = $1"#)
                .bind(&fx.run_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(effects, 0, "ask_user writes no effect row");
    })
    .await;
}
