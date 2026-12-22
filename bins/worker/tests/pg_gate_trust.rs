//! TOOL-5 step 1 gated PG acceptance: run trust
//! loaders — owner words, trusted sites, taint
//! inputs, connector keys, and the rules cache.

use std::sync::Arc;

use serde_json::json;
use sqlx::PgPool;

use rakazo_adapters::types::AbortSignal;
use rakazo_worker::run_tools::context::{
    RunLease, RunScope, RunSource, RunToolContext, RunToolScope, ToolDeps,
};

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
    sqlx::query(r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "createdAt", "updatedAt") VALUES ($1, $2, $3, $4, $5, 'work', 'running', now(), now())"#)
        .bind(&fx.task).bind(&fx.space).bind(&fx.bot).bind(&fx.thread).bind(&fx.user).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO messages (id, "threadId", seq, role, blocks, "botId", "authorUserId", "searchTokens", "createdAt") VALUES ($1, $2, 1, 'user', $3, $4, $5, '{}', now())"#)
        .bind(&fx.source_message_id).bind(&fx.thread)
        .bind(json!([{"kind": "text", "text": "Please check https://example.com/docs and also mysite.org"}]))
        .bind(&fx.bot).bind(&fx.user)
        .execute(pool).await.unwrap();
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

async fn add_effect(
    pool: &PgPool,
    fx: &Fx,
    kind: &str,
    status: &str,
    request: serde_json::Value,
    review_decision: Option<&str>,
) {
    sqlx::query(
        r#"INSERT INTO external_effects (id, "spaceId", "runId", kind, "idempotencyKey", status, request, result, "reviewDecision", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, $6, $7, '{}'::jsonb, $8, now(), now())"#,
    )
    .bind(format!("eff_{}_{}", kind, nonce()))
    .bind(&fx.space)
    .bind(&fx.run_id)
    .bind(kind)
    .bind(format!("key_{}_{}", kind, nonce()))
    .bind(status)
    .bind(&request)
    .bind(review_decision)
    .execute(pool)
    .await
    .unwrap();
}

/// Owner words name trusted sites; passed site effects
/// add theirs; review-passed effects do not.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_trust_owner_words_and_sites() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "trust1").await;
        add_effect(
            &pool,
            &fx,
            "web_fetch",
            "completed",
            json!({"url": "https://passed.example/page"}),
            None,
        )
        .await;
        add_effect(
            &pool,
            &fx,
            "web_fetch",
            "completed",
            json!({"url": "https://reviewed.example/page"}),
            Some("pass"),
        )
        .await;
        add_effect(
            &pool,
            &fx,
            "web_fetch",
            "intended",
            json!({"url": "https://pending.example/page"}),
            None,
        )
        .await;
        // A typed (free-text) answer names another site;
        // a picked choice does not count as owner words.
        sqlx::query(
            r#"INSERT INTO messages (id, "threadId", seq, role, blocks, "botId", "authorUserId", "runId", "searchTokens", "createdAt")
               VALUES ($1, $2, 5, 'bot', $3, $4, $5, $6, '{}', now())"#,
        )
        .bind(format!("msg_typed_{}", nonce()))
        .bind(&fx.thread)
        .bind(json!([
            {"kind": "ask", "text": "Where?", "status": "answered", "answer": "try typed.example.org", "actions": [{"id": "choice-1", "label": "One"}]},
            {"kind": "ask", "text": "Pick", "status": "answered", "answer": "One", "actions": [{"id": "choice-1", "label": "One"}]},
        ]))
        .bind(&fx.bot)
        .bind(&fx.user)
        .bind(&fx.run_id)
        .execute(&pool)
        .await
        .unwrap();

        let trust = ctx(&pool, &fx).trust().clone();
        let words = trust.load_owner_words().await.unwrap();
        assert!(words.contains("example.com/docs"), "starting words: {words}");
        assert!(words.contains("typed.example.org"), "typed answer counts: {words}");
        let sites = trust.load_trusted_sites().await.unwrap();
        assert!(sites.contains("example.com"), "owner site: {sites:?}");
        assert!(sites.contains("passed.example"), "passed effect site: {sites:?}");
        // Sites normalize to registrable domains: the
        // typed answer's typed.example.org is example.org.
        assert!(sites.contains("example.org"), "typed-answer site: {sites:?}");
        assert!(!sites.contains("reviewed.example"), "review-passed excluded: {sites:?}");
        assert!(!sites.contains("pending.example"), "unpassed excluded: {sites:?}");
        assert!(trust.routine_names_new_site("see https://fresh.example/x").await.unwrap());
        assert!(!trust.routine_names_new_site("see https://example.com/other").await.unwrap());
    })
    .await;
}

/// Taint inputs and connector trust keys.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_trust_taint_and_connectors() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "trust2").await;
        let context = ctx(&pool, &fx);
        assert!(!context.is_run_tainted().await.unwrap(), "one attempt, no intake");

        sqlx::query(
            r#"INSERT INTO attempts (id, "runId", fence, status, "startedAt") VALUES ($1, $2, 8, 'running', now())"#,
        )
        .bind(format!("attempt2_{}", nonce()))
        .bind(&fx.run_id)
        .execute(&pool)
        .await
        .unwrap();
        let context2 = ctx(&pool, &fx);
        assert!(context2.is_run_tainted().await.unwrap(), "second attempt taints");
        assert!(context2.is_run_tainted_beyond_own_computer().await.unwrap());

        // Passed connector effect contributes trust keys.
        add_effect(&pool, &fx, "gmail_list", "completed", json!({}), None).await;
        let keys = context2.trust().load_trusted_connectors().await.unwrap();
        assert!(
            keys.iter().any(|key| key.starts_with("kind:")),
            "connector keys: {keys:?}"
        );
    })
    .await;

    // Claimed outside steering taints through intake.
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "trust3").await;
        sqlx::query(
            r#"INSERT INTO messages (id, "threadId", seq, role, blocks, "botId", "authorUserId", "searchTokens", "createdAt")
               VALUES ($1, $2, 9, 'user', $3, $4, $5, '{}', now())"#,
        )
        .bind(format!("msg_out_{}", nonce()))
        .bind(&fx.thread)
        .bind(json!([{"kind": "channel_message", "text": "hi"}]))
        .bind(&fx.bot)
        .bind(&fx.user)
        .execute(&pool)
        .await
        .unwrap();
        let context = ctx(&pool, &fx);
        assert!(!context.is_run_tainted().await.unwrap());
        assert!(!context.trust().received_outside_message().await.unwrap());
    })
    .await;
}

/// Rules load once and reload after forget.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_trust_rules_cache() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "trust4").await;
        let trust = ctx(&pool, &fx).trust().clone();
        let first = trust.load_approval_rules().await.unwrap();
        assert!(first.is_empty());
        sqlx::query(
            r#"INSERT INTO user_action_approval_rules (id, "userId", effect, "matchKind", "matchValue", "createdAt")
               VALUES ($1, $2, 'always_allow', 'tool', 'web_fetch', now())"#,
        )
        .bind(format!("rule_{}", nonce()))
        .bind(&fx.user)
        .execute(&pool)
        .await
        .unwrap();
        let cached = trust.load_approval_rules().await.unwrap();
        assert!(cached.is_empty(), "still cached");
        trust.forget_rules();
        let reloaded = trust.load_approval_rules().await.unwrap();
        assert_eq!(reloaded.len(), 1);
        let preference = trust.load_auto_review_preference().await.unwrap();
        assert!(preference.enabled, "product default enables auto review");
    })
    .await;
}
