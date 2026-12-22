//! TOOL-11 step 4 gated PG acceptance: the `ask_user`
//! tool through the executor (validations, pause shape,
//! no effect row) and the dispatch pause consumer
//! (`pause_for_answer`) against a running canonical run.

use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;

use serde_json::{Value, json};
use sqlx::PgPool;

use rakazo_adapters::agent_runtime::{AgentRunRequest, ScriptedAskAction};
use rakazo_adapters::tools_executor::ask_info_from_result;
use rakazo_adapters::types::AbortSignal;
use rakazo_worker::run_tools::ask_user;
use rakazo_worker::run_tools::context::{
    RunLease, RunScope, RunSource, RunToolContext, RunToolScope, ToolDeps,
};
use rakazo_worker::run_tools::execute::{NoPersonGate, RunToolExecutor};
use rakazo_worker::run_tools::occurrence::Occurrences;
use rakazo_worker::run_tools::registry::{Registry, ToolRegistrar};
use rakazo_worker::run_tools::reply::{Finish, ToolCall, ToolError};
use rakazo_worker::run_turn::TurnWiring;
use rakazo_worker::run_turn::pause::{PauseForAnswer, pause_for_answer};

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
    sqlx::query(r#"INSERT INTO rakazo_runs (run_id, bot_id, thread_id, prompt, status, status_history, task_id, space_id, user_id, created_at, updated_at, trigger) VALUES ($1, $2, $3, 'work', 'running', '["running"]'::jsonb, $4, $5, $6, now(), now(), 'user')"#)
        .bind(&fx.run_id).bind(&fx.bot).bind(&fx.thread).bind(&fx.task).bind(&fx.space).bind(&fx.user)
        .execute(pool).await.unwrap();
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

async fn make_executor(
    pool: &PgPool,
    fx: &Fx,
) -> (Arc<RunToolExecutor>, Arc<RunToolContext>) {
    let deps = ToolDeps::from_pool(pool.clone(), None);
    let mut registrar = ToolRegistrar::default();
    ask_user::register(&mut registrar, &deps);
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
        Arc::new(NoPersonGate),
    ));
    (executor, ctx)
}

fn call(args: Value) -> ToolCall {
    ToolCall {
        name: "ask_user".to_owned(),
        args,
        execution_id: format!("exec-{}", nonce()),
        effect_id: None,
        effect_key: String::new(),
        observer: None,
        previously_started: false,
    }
}

fn error_text(value: &Value) -> String {
    value
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// A valid ask pauses with the choice actions, records
/// no effect row, and redacts the detail in prepare.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_ask_user_valid_pauses() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "askvalid").await;
        let (executor, ctx) = make_executor(&pool, &fx).await;
        ctx.add_secrets(["sk-live-1234567890abcdef".to_owned()]);
        let ask_call = call(json!({
            "question": "Which draft should I send?",
            "detail": "Use sk-live-1234567890abcdef verbatim",
            "options": ["Draft A", "Draft B"],
        }));
        let execution_id = ask_call.execution_id.clone();
        let outcome = executor.execute(ask_call).await.unwrap();
        let info = ask_info_from_result(&outcome.value).expect("ask pause result");
        assert_eq!(info.execution_id, execution_id);
        assert_eq!(info.question, "Which draft should I send?");
        let detail = info.detail.expect("detail present");
        assert!(!detail.contains("sk-live-1234567890abcdef"), "detail redacted: {detail}");
        assert_eq!(
            info.actions,
            vec![
                ("choice-1".to_owned(), "Draft A".to_owned()),
                ("choice-2".to_owned(), "Draft B".to_owned()),
            ]
        );
        assert_eq!(executor.finish_requested(), Some(Finish::Pause));
        let effects: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM external_effects WHERE "runId" = $1"#,
        )
        .bind(&fx.run_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(effects, 0, "ask_user writes no effect row");
    })
    .await;
}

/// Blank question, filler, and bad option counts are
/// turned back into the model with TS's messages (the
/// count case may be stopped earlier by schema).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_ask_user_validations() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "askvalid2").await;
        let (executor, _ctx) = make_executor(&pool, &fx).await;

        let blank = executor
            .execute(call(json!({
                "question": "   ",
                "options": ["One", "Two"],
            })))
            .await
            .unwrap();
        assert!(
            error_text(&blank.value).contains("NO_RESPONSE"),
            "blank question: {}",
            blank.value
        );

        let filler = executor
            .execute(call(json!({
                "question": "placeholder",
                "options": ["x", "y"],
            })))
            .await
            .unwrap();
        assert!(
            error_text(&filler.value).contains("needs the actual question"),
            "filler: {}",
            filler.value
        );

        // Schema stops the count before the handler sees
        // it (framework order: schema, then prepare).
        let one_option = executor
            .execute(call(json!({
                "question": "Which one?",
                "options": ["Only"],
            })))
            .await;
        match one_option {
            Err(ToolError::Failed(message)) => {
                assert!(message.contains("too few items"), "count: {message}");
            }
            other => panic!("single option rejected by schema, got {other:?}"),
        }
    })
    .await;
}

/// The pause consumer writes the pending card, waits
/// the run, and refuses a stale fence.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_pause_for_answer_writes_card() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "askpause").await;
        let scope = scope(&fx);
        let mut request = AgentRunRequest {
            run_id: fx.run_id.clone(),
            ..AgentRunRequest::default()
        };
        let wiring = TurnWiring::wire(
            &mut request,
            Some(pool.clone()),
            None,
            Some(&scope),
            None,
            AbortSignal::new(),
        )
        .await
        .unwrap();
        let actions = vec![
            ScriptedAskAction {
                id: "choice-1".to_owned(),
                label: "Alpha".to_owned(),
            },
            ScriptedAskAction {
                id: "choice-2".to_owned(),
                label: "Beta".to_owned(),
            },
        ];
        let paused = pause_for_answer(PauseForAnswer {
            pool: &pool,
            ring: None,
            wiring: &wiring,
            scope: &scope,
            secrets: &[],
            execution_id: None,
            text: "Pick one?",
            detail: Some("Some context"),
            actions: Some(&actions),
        })
        .await
        .unwrap();
        assert!(paused);
        let status: String =
            sqlx::query_scalar(r#"SELECT status FROM runs WHERE id = $1"#)
                .bind(&fx.run_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(status, "waiting_input");
        let blocks: Value = sqlx::query_scalar(
            r#"SELECT blocks FROM messages WHERE "threadId" = $1 AND role = 'bot' ORDER BY seq DESC LIMIT 1"#,
        )
        .bind(&fx.thread)
        .fetch_one(&pool)
        .await
        .unwrap();
        let block = &blocks[0];
        assert_eq!(block["kind"], "ask");
        assert_eq!(block["text"], "Pick one?");
        assert_eq!(block["status"], "pending");
        assert_eq!(block["detail"], "Some context");
        assert_eq!(block["detailFormat"], "text");
        assert_eq!(block["actions"][0]["id"], "choice-1");
        assert_eq!(block["actions"][1]["label"], "Beta");

        // A second pause under the same fence finds the
        // lease gone.
        let again = pause_for_answer(PauseForAnswer {
            pool: &pool,
            ring: None,
            wiring: &wiring,
            scope: &scope,
            secrets: &[],
            execution_id: None,
            text: "Pick one?",
            detail: None,
            actions: Some(&actions),
        })
        .await
        .unwrap();
        assert!(!again);
    })
    .await;
}
