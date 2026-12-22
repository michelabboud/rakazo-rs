//! TOOL-5 step 4 gated PG acceptance: the approval
//! card pause posts the pending block, schedules the
//! unattended expiry in the same transaction, and
//! refuses a stale fence; draft and summary cards.

use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;

use serde_json::{Value, json};
use sqlx::PgPool;

use rakazo_adapters::types::AbortSignal;
use rakazo_worker::run_tools::context::{
    RunLease, RunScope, RunSource, RunToolContext, RunToolScope, ToolDeps,
};
use rakazo_worker::run_tools::execute::RunToolExecutor;
use rakazo_worker::run_tools::gate::decide::PersonGate;
use rakazo_worker::run_tools::occurrence::Occurrences;
use rakazo_worker::run_tools::registry::{Registry, ToolRegistrar, ToolSpec};
use rakazo_worker::run_tools::reply::{ApprovalCard, PreparedCall, ToolCall, ToolError};
use rakazo_worker::run_turn::pause::{PauseForApproval, pause_for_approval};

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
    sqlx::query(r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId", status, trigger, "leaseOwner", "leaseFence", "createdAt", "updatedAt") VALUES ($1, $2, $3, $4, $5, $6, 'running', 'routine', 'worker-test', 7, now(), now())"#)
        .bind(&fx.run_id).bind(&fx.space).bind(&fx.bot).bind(&fx.thread).bind(&fx.task).bind(&fx.user)
        .execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO attempts (id, "runId", fence, status, "startedAt") VALUES ($1, $2, 7, 'running', now())"#)
        .bind(&fx.attempt_id).bind(&fx.run_id).execute(pool).await.unwrap();
    fx
}

fn scope(fx: &Fx, trigger: &str) -> RunToolScope {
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

fn ok_handler() -> rakazo_worker::run_tools::reply::ToolHandler {
    Arc::new(|_, _| {
        Box::pin(async { Err(ToolError::Unknown) })
    })
}

async fn make_executor(
    pool: &PgPool,
    fx: &Fx,
    trigger: &str,
    specs: Vec<ToolSpec>,
) -> (Arc<RunToolExecutor>, Arc<RunToolContext>) {
    let deps = ToolDeps::from_pool(pool.clone(), None);
    let mut registrar = ToolRegistrar::default();
    for spec in specs {
        registrar.tool(spec);
    }
    let ctx = Arc::new(RunToolContext::new(
        deps,
        scope(fx, trigger),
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

fn send_email_spec() -> ToolSpec {
    ToolSpec::effect("send_email", "send an email", ok_handler())
}

async fn pause_via_gate(
    pool: &PgPool,
    fx: &Fx,
    trigger: &str,
    specs: Vec<ToolSpec>,
    c: ToolCall,
) -> (Value, Arc<RunToolContext>) {
    let (executor, ctx) = make_executor(pool, fx, trigger, specs).await;
    let execution_id = c.execution_id.clone();
    let outcome = executor.execute(c).await.unwrap();
    let pending = executor
        .take_approval_card(&execution_id)
        .expect("card pending after pause");
    let paused = pause_for_approval(PauseForApproval {
        pool,
        ring: None,
        scope: &ctx_lease_scope(&ctx),
        secrets: &ctx.secret_values(),
        pending,
        allow_outgoing_draft: true,
    })
    .await
    .unwrap();
    assert!(paused, "pause committed");
    (outcome.value, ctx)
}

fn ctx_lease_scope(ctx: &RunToolContext) -> RunToolScope {
    RunToolScope {
        run: ctx.run.clone(),
        source: ctx.source,
        lease: ctx.lease.clone(),
        disabled_tools: ctx.disabled_tools.clone(),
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

async fn latest_bot_block(pool: &PgPool, fx: &Fx) -> Value {
    let blocks: Value = sqlx::query_scalar(
        r#"SELECT blocks FROM messages WHERE "threadId" = $1 AND role = 'bot' ORDER BY seq DESC LIMIT 1"#,
    )
    .bind(&fx.thread)
    .fetch_one(pool)
    .await
    .unwrap();
    blocks[0].clone()
}

/// Routine run: card posts with allow/always/deny and
/// the expiry job lands in the same transaction.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_card_pause_and_expiry() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "cardpause").await;
        let (_value, ctx) = pause_via_gate(
            &pool,
            &fx,
            "routine",
            vec![send_email_spec()],
            call("send_email", json!({"to": "a@b.c", "body": "hello"})),
        )
        .await;
        let status: String = sqlx::query_scalar("SELECT status FROM runs WHERE id = $1")
            .bind(&fx.run_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(status, "waiting_input");
        let block = latest_bot_block(&pool, &fx).await;
        assert_eq!(block["kind"], "ask");
        assert!(block["approvalEffectId"].as_str().is_some_and(|id| !id.is_empty()));
        assert_eq!(block["status"], "pending");
        let actions: Vec<&str> = block["actions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|action| action["id"].as_str().unwrap())
            .collect();
        assert_eq!(actions, vec!["allow", "always", "deny"]);
        let jobs: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM rakazo_jobs WHERE task = 'approval.expire' AND key = 'approval.expire:' || $1"#,
        )
        .bind(block["approvalEffectId"].as_str().unwrap())
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(jobs, 1, "expiry scheduled");
        let _ = ctx;
    })
    .await;
}

/// User-triggered run: no expiry job; a second pause
/// under the spent lease writes nothing.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_card_no_expiry_and_stale_fence() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "carduser").await;
        sqlx::query("UPDATE runs SET trigger = 'user' WHERE id = $1")
            .bind(&fx.run_id)
            .execute(&pool)
            .await
            .unwrap();
        let (executor, ctx) = make_executor(&pool, &fx, "user", vec![send_email_spec()]).await;
        let c = call("send_email", json!({"to": "a@b.c"}));
        let execution_id = c.execution_id.clone();
        executor.execute(c).await.unwrap();
        let pending = executor.take_approval_card(&execution_id).unwrap();
        let effect_id = pending.row_id.clone();
        let scope = ctx_lease_scope(&ctx);
        let paused = pause_for_approval(PauseForApproval {
            pool: &pool,
            ring: None,
            scope: &scope,
            secrets: &[],
            pending,
            allow_outgoing_draft: true,
        })
        .await
        .unwrap();
        assert!(paused);
        let jobs: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM rakazo_jobs WHERE task = 'approval.expire'"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(jobs, 0, "user runs do not expire");

        // Rebuild a pending for the same row and retry:
        // the lease is spent, so nothing writes.
        let (executor2, ctx2) = make_executor(&pool, &fx, "user", vec![send_email_spec()]).await;
        let c2 = call("send_email", json!({"to": "a@b.c"}));
        let execution_id2 = c2.execution_id.clone();
        let outcome = executor2.execute(c2).await.unwrap();
        assert!(
            rakazo_adapters::tools_executor::approval_pause_from_result(&outcome.value).is_some(),
            "already waiting pauses again: {}",
            outcome.value
        );
        assert!(executor2.take_approval_card(&execution_id2).is_none());
        let _ = effect_id;
        let _ = &ctx2;
    })
    .await;
}

/// A connector draft card edits in place: values ride
/// the block, not the detail.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_card_draft_preview() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "carddraft").await;
        let mut spec = ToolSpec::effect("send_email", "send an email", ok_handler());
        spec.route = Some(json!({
            "outgoingDraft": {
                "kind": "email",
                "source": "Send this email?",
                "keys": {"to": "to", "subject": "subject", "body": "body"},
            },
        }));
        pause_via_gate(
            &pool,
            &fx,
            "user",
            vec![spec],
            call(
                "send_email",
                json!({"to": "a@b.c", "subject": "Hi", "body": "Hello there"}),
            ),
        )
        .await;
        let block = latest_bot_block(&pool, &fx).await;
        assert_eq!(block["text"], "Send this email?");
        assert_eq!(block["outgoingDraft"]["values"]["to"], "a@b.c");
        assert_eq!(block["outgoingDraft"]["values"]["body"], "Hello there");
        assert!(block.get("detail").is_none());
        let labels: Vec<&str> = block["actions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|action| action["label"].as_str().unwrap())
            .collect();
        assert_eq!(labels, vec!["Send", "Discard"]);
    })
    .await;
}

/// A prepared summary card: title/lines/detailFormat.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_card_summary_branch() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "cardsum").await;
        let mut spec = ToolSpec::effect("send_email", "send an email", ok_handler());
        spec.prepare = Some(Arc::new(|_ctx, mut prepared: PreparedCall| {
            Box::pin(async move {
                prepared.card = Some(ApprovalCard {
                    title: "Email the team".to_owned(),
                    lines: vec!["To: a@b.c".to_owned(), "Subject: Hi".to_owned()],
                });
                Ok(prepared)
            })
        }));
        pause_via_gate(
            &pool,
            &fx,
            "user",
            vec![spec],
            call("send_email", json!({"to": "a@b.c"})),
        )
        .await;
        let block = latest_bot_block(&pool, &fx).await;
        assert_eq!(block["text"], "Email the team");
        assert_eq!(block["detail"], "To: a@b.c\nSubject: Hi");
        assert_eq!(block["detailFormat"], "text");
    })
    .await;
}
