//! TOOL-5 step 2 gated PG acceptance: call facts —
//! site sends and their refusals, screenshot double
//! naming, batch identification, routine watch flags.

use std::sync::Arc;

use serde_json::{Value, json};
use sqlx::PgPool;

use rakazo_adapters::types::AbortSignal;
use rakazo_worker::run_tools::context::{
    RunLease, RunScope, RunSource, RunToolContext, RunToolScope, ToolDeps,
};
use rakazo_worker::run_tools::gate::facts::derive_facts;
use rakazo_worker::run_tools::registry::ToolSpec;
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

struct Fx {
    org: String,
    user: String,
    space: String,
    bot: String,
    thread: String,
    task: String,
    run_id: String,
    attempt_id: String,
    source_message_id: String,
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
        source_message_id: format!("msg_src_{tag}_{run}"),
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
    sqlx::query(r#"INSERT INTO messages (id, "threadId", seq, role, blocks, "botId", "authorUserId", "searchTokens", "createdAt") VALUES ($1, $2, 1, 'user', $3, $4, $5, '{}', now())"#)
        .bind(&fx.source_message_id).bind(&fx.thread)
        .bind(json!([{"kind": "text", "text": "check https://given.example/docs"}]))
        .bind(&fx.bot).bind(&fx.user)
        .execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "createdAt", "updatedAt") VALUES ($1, $2, $3, $4, $5, 'work', 'running', now(), now())"#)
        .bind(&fx.task).bind(&fx.space).bind(&fx.bot).bind(&fx.thread).bind(&fx.user).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId", status, trigger, "sourceMessageId", "leaseOwner", "leaseFence", "createdAt", "updatedAt") VALUES ($1, $2, $3, $4, $5, $6, 'running', 'user', $7, 'worker-test', 7, now(), now())"#)
        .bind(&fx.run_id).bind(&fx.space).bind(&fx.bot).bind(&fx.thread).bind(&fx.task).bind(&fx.user).bind(&fx.source_message_id)
        .execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO attempts (id, "runId", fence, status, "startedAt") VALUES ($1, $2, 7, 'running', now())"#)
        .bind(&fx.attempt_id).bind(&fx.run_id).execute(pool).await.unwrap();
    fx
}

fn ctx(pool: &PgPool, fx: &Fx) -> Arc<RunToolContext> {
    let deps = ToolDeps::from_pool(pool.clone(), None);
    Arc::new(RunToolContext::new(
        deps,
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
                source_message_id: Some(fx.source_message_id.clone()),
                client_nonce: None,
                timezone: None,
            },
            source: RunSource::OwnerStarted,
            lease: Some(RunLease {
                owner: "worker-test".to_owned(),
                fence: 7,
                copy_fence: 1,
            }),
            disabled_tools: Default::default(),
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
        },
        AbortSignal::new(),
        Default::default(),
    ))
}

fn prepared(name: &str, args: Value) -> PreparedCall {
    let mut call = PreparedCall::from_call(&ToolCall {
        name: name.to_owned(),
        args,
        execution_id: format!("exec-{}", nonce()),
        effect_id: None,
        effect_key: String::new(),
        observer: None,
        previously_started: false,
    });
    call.declared_read_only = Some(false);
    call
}

fn spec(name: &'static str) -> ToolSpec {
    ToolSpec::effect(name, "test", Arc::new(|_, _| {
        Box::pin(async { Err(rakazo_worker::run_tools::reply::ToolError::Unknown) })
    }))
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_facts_site_sends() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "facts1").await;
        let context = ctx(&pool, &fx);

        let bad = derive_facts(
            &context,
            &spec("web_fetch"),
            &prepared("web_fetch", json!({"url": "ftp://example.com/x"})),
        )
        .await
        .unwrap();
        assert_eq!(bad.refusal.as_ref().map(|r| r.code), Some("fetch_url_invalid"));

        let long_url = format!("https://example.com/{}", "a".repeat(2100));
        let long = derive_facts(
            &context,
            &spec("web_fetch"),
            &prepared("web_fetch", json!({"url": long_url})),
        )
        .await
        .unwrap();
        assert_eq!(long.refusal.as_ref().map(|r| r.code), Some("fetch_url_too_long"));

        let fresh = derive_facts(
            &context,
            &spec("web_fetch"),
            &prepared("web_fetch", json!({"url": "https://fresh.example/page"})),
        )
        .await
        .unwrap();
        assert!(fresh.site_new);
        assert!(fresh.refusal.is_none());

        let given = derive_facts(
            &context,
            &spec("web_fetch"),
            &prepared("web_fetch", json!({"url": "https://given.example/other"})),
        )
        .await
        .unwrap();
        assert!(!given.site_new, "owner-named site is given");

        let docs = derive_facts(
            &context,
            &spec("web_fetch"),
            &prepared("web_fetch", json!({"url": "https://rakazo.com/docs/memory.md"})),
        )
        .await
        .unwrap();
        assert!(!docs.site_new, "docs pages are given to web_fetch");

        // paid_request without a url sends nowhere yet.
        let paid = derive_facts(
            &context,
            &spec("paid_request"),
            &prepared("paid_request", json!({"purchaseId": "p1"})),
        )
        .await
        .unwrap();
        assert!(paid.site.is_none() && paid.refusal.is_none());
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_facts_screenshot_batch_watch() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "facts2").await;
        let context = ctx(&pool, &fx);

        // T5-2: a screenshot attach is also judged as
        // computer_observe.
        let shot = derive_facts(
            &context,
            &spec("attach_file"),
            &prepared("attach_file", json!({"screenshot": true})),
        )
        .await
        .unwrap();
        assert!(shot.approval_tool_names.iter().any(|n| n == "computer_observe"));
        assert!(shot.attaches_screenshot);

        // T5-1: a batch entry naming no action is
        // unidentified and must ask.
        let mut batch_spec = spec("gmail_batch");
        batch_spec.route = Some(json!({
            "connectorId": "gmail-conn",
            "toolName": "gmail_batch",
            "batch": {"items": "actions", "action": "tool"},
        }));
        let mut call = prepared(
            "gmail_batch",
            json!({"actions": [{"tool": "gmail_send"}, {"tool": "  "}]}),
        );
        call.via_connector = true;
        let batch = derive_facts(&context, &batch_spec, &call).await.unwrap();
        assert!(batch.unidentified_action);
        assert_eq!(batch.approval_tool_names, vec!["gmail_send".to_owned()]);
        assert!(batch.connector_trusts.iter().any(|k| k.starts_with("kind:")));

        // T5-10/T5-4: an http watch is an unattended
        // site send; a command watch is unattended too.
        let http_watch = derive_facts(
            &context,
            &spec("schedule_create"),
            &prepared(
                "schedule_create",
                json!({"watch": {"kind": "http", "url": "https://watch.example/feed"}}),
            ),
        )
        .await
        .unwrap();
        assert!(http_watch.unattended_watch);
        assert_eq!(http_watch.site.as_deref(), Some("watch.example"));
        assert!(http_watch.site_new);

        let command_watch = derive_facts(
            &context,
            &spec("schedule_create"),
            &prepared(
                "schedule_create",
                json!({"watch": {"kind": "command", "command": "make tea"}}),
            ),
        )
        .await
        .unwrap();
        assert!(command_watch.unattended_watch);
        assert!(command_watch.site.is_none());
    })
    .await;
}
