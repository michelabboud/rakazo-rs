//! MSG-27 acceptance at the tool layer (B2 offers, B3/B8
//! validation order, B21/B26 group rules, B27-B29 post):
//! the three tools through the executor.

use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;

use serde_json::{Value, json};
use sqlx::PgPool;

use rakazo_adapters::types::AbortSignal;
use rakazo_worker::run_tools::bot_messages;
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
    space: String,
    bot_a: String,
    bot_b: String,
    thread_a: String,
    thread_b: String,
    group: String,
    group_thread: String,
    run_a: String,
    attempt_a: String,
    run_g: String,
    attempt_g: String,
}

async fn seed(pool: &PgPool, tag: &str) -> Fx {
    let run = nonce();
    let fx = Fx {
        org: format!("org_{tag}_{run}"),
        user: format!("user_{tag}_{run}"),
        space: format!("space_{tag}_{run}"),
        bot_a: format!("botA_{tag}_{run}"),
        bot_b: format!("botB_{tag}_{run}"),
        thread_a: format!("threadA_{tag}_{run}"),
        thread_b: format!("threadB_{tag}_{run}"),
        group: format!("group_{tag}_{run}"),
        group_thread: format!("gthread_{tag}_{run}"),
        run_a: format!("runA_{tag}_{run}"),
        attempt_a: format!("attemptA_{tag}_{run}"),
        run_g: format!("runG_{tag}_{run}"),
        attempt_g: format!("attemptG_{tag}_{run}"),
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
    for (bot, thread, name) in [(&fx.bot_a, &fx.thread_a, "Alpha"), (&fx.bot_b, &fx.thread_b, "Beta")] {
        sqlx::query(r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "createdAt", "updatedAt") VALUES ($1, $2, $3, $4, 'blue', 'shared', now(), now())"#)
            .bind(bot).bind(&fx.space).bind(&fx.user).bind(name).execute(pool).await.unwrap();
        sqlx::query(r#"INSERT INTO threads (id, "spaceId", "userId", "botId", "createdAt") VALUES ($1, $2, $3, $4, now())"#)
            .bind(thread).bind(&fx.space).bind(&fx.user).bind(bot).execute(pool).await.unwrap();
    }
    sqlx::query(r#"INSERT INTO chat_groups (id, "spaceId", "userId", name, "createdAt", "updatedAt") VALUES ($1, $2, $3, 'Team', now(), now())"#)
        .bind(&fx.group).bind(&fx.space).bind(&fx.user).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO threads (id, "spaceId", "userId", "groupId", "createdAt") VALUES ($1, $2, $3, $4, now())"#)
        .bind(&fx.group_thread).bind(&fx.space).bind(&fx.user).bind(&fx.group).execute(pool).await.unwrap();
    for bot in [&fx.bot_a, &fx.bot_b] {
        sqlx::query(r#"INSERT INTO chat_group_members (id, "groupId", "botId", "createdAt") VALUES ($1, $2, $3, now())"#)
            .bind(format!("gm_{bot}")).bind(&fx.group).bind(bot).execute(pool).await.unwrap();
    }
    seed_run(pool, &fx, &fx.bot_a, &fx.thread_a, "user", &fx.run_a, &fx.attempt_a).await;
    seed_run(pool, &fx, &fx.bot_a, &fx.group_thread, "user", &fx.run_g, &fx.attempt_g).await;
    fx
}

async fn seed_run(pool: &PgPool, fx: &Fx, bot: &str, thread: &str, trigger: &str, run_id: &str, attempt_id: &str) {
    let task_id = format!("task_{run_id}");
    sqlx::query(r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "createdAt", "updatedAt") VALUES ($1, $2, $3, $4, $5, 'work', 'running', now(), now())"#)
        .bind(&task_id).bind(&fx.space).bind(bot).bind(thread).bind(&fx.user).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId", status, trigger, "leaseOwner", "leaseFence", "createdAt", "updatedAt") VALUES ($1, $2, $3, $4, $5, $6, 'running', $7, 'worker-test', 7, now(), now())"#)
        .bind(run_id).bind(&fx.space).bind(bot).bind(thread).bind(&task_id).bind(&fx.user).bind(trigger)
        .execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO attempts (id, "runId", fence, status, "startedAt") VALUES ($1, $2, 7, 'running', now())"#)
        .bind(attempt_id).bind(run_id).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO rakazo_runs (run_id, bot_id, thread_id, prompt, status, status_history, task_id, space_id, user_id, created_at, updated_at, trigger) VALUES ($1, $2, $3, 'work', 'running', '["running"]'::jsonb, $4, $5, $6, now(), now(), $7)"#)
        .bind(run_id).bind(bot).bind(thread).bind(&task_id).bind(&fx.space).bind(&fx.user).bind(trigger)
        .execute(pool).await.unwrap();
}

#[derive(Clone)]
struct ScopeKnobs {
    thread: String,
    run_id: String,
    attempt: String,
    group_id: Option<String>,
    private_member: Option<String>,
    trigger: String,
    has_teammates: bool,
    has_groups: bool,
    group_reply_optional: bool,
    cloud_agent_configured: bool,
    cloud_agent_cleanup: bool,
}

fn knobs(fx: &Fx) -> ScopeKnobs {
    ScopeKnobs {
        thread: fx.thread_a.clone(),
        run_id: fx.run_a.clone(),
        attempt: fx.attempt_a.clone(),
        group_id: None,
        private_member: None,
        trigger: "user".to_owned(),
        has_teammates: true,
        has_groups: true,
        group_reply_optional: false,
        cloud_agent_configured: false,
        cloud_agent_cleanup: false,
    }
}

fn scope(fx: &Fx, k: &ScopeKnobs) -> RunToolScope {
    RunToolScope {
        run: RunScope {
            run_id: k.run_id.clone(),
            task_id: Some(format!("task_{}", k.run_id)),
            attempt_id: Some(k.attempt.clone()),
            space_id: fx.space.clone(),
            organization_id: fx.org.clone(),
            bot_id: fx.bot_a.clone(),
            bot_name: "Alpha".to_owned(),
            bot_owner_id: fx.user.clone(),
            user_id: fx.user.clone(),
            thread_id: k.thread.clone(),
            group_id: k.group_id.clone(),
            private_member_id: k.private_member.clone(),
            trigger: k.trigger.clone(),
            routine_id: None,
            source_message_id: None,
            client_nonce: None,
            timezone: None,
        },
        source: if k.group_id.is_some() {
            RunSource::Group
        } else if k.private_member.is_some() {
            RunSource::PrivateChat
        } else {
            RunSource::OwnerStarted
        },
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
        has_teammates: k.has_teammates,
        agent_connections_enabled: false,
        payment_wallet_connected: false,
        has_groups: k.has_groups,
        group_reply_optional: k.group_reply_optional,
        cloud_agent_configured: k.cloud_agent_configured,
        cloud_agent_cleanup: k.cloud_agent_cleanup,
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
    k: &ScopeKnobs,
) -> (Arc<RunToolExecutor>, Arc<RunToolContext>) {
    let deps = ToolDeps::from_pool(pool.clone(), None);
    let mut registrar = ToolRegistrar::default();
    bot_messages::register(&mut registrar, &deps);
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
    let executor = Arc::new(RunToolExecutor::new(
        Arc::clone(&ctx),
        Arc::new(registry),
        Arc::new(Occurrences::new()),
        Arc::new(NoPersonGate),
    ));
    (executor, ctx)
}

async fn build_only(pool: &PgPool, fx: &Fx, k: &ScopeKnobs) -> Registry {
    let deps = ToolDeps::from_pool(pool.clone(), None);
    let mut registrar = ToolRegistrar::default();
    bot_messages::register(&mut registrar, &deps);
    let ctx = Arc::new(RunToolContext::new(
        deps,
        scope(fx, k),
        AbortSignal::new(),
        BTreeSet::new(),
    ));
    Registry::build(registrar, ctx).await.expect("registry builds")
}

fn call(name: &str, args: Value) -> ToolCall {
    ToolCall {
        name: name.to_owned(),
        args,
        execution_id: format!("exec-{}", nonce()),
        effect_id: None,
        effect_key: format!("effect-{}", nonce()),
        observer: None,
        previously_started: false,
    }
}

fn error_text(value: &Value) -> String {
    value.get("error").and_then(Value::as_str).unwrap_or_default().to_owned()
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn offers_table() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "offers").await;
        // Plain shared chat with teammates and a group.
        let plain = build_only(&pool, &fx, &knobs(&fx)).await;
        assert!(plain.is_offered("message_bot"));
        assert!(plain.is_offered("handoff_to_bot"));
        assert!(plain.is_offered("post_to_group"));
        // No teammates: message_bot hidden (B2).
        let mut k = knobs(&fx);
        k.has_teammates = false;
        let alone = build_only(&pool, &fx, &k).await;
        assert!(!alone.is_offered("message_bot"));
        assert!(!alone.unavailable_reasons.contains_key("message_bot"));
        // No other group: post hidden.
        let mut k = knobs(&fx);
        k.has_groups = false;
        let groupless = build_only(&pool, &fx, &k).await;
        assert!(!groupless.is_offered("post_to_group"));
        // In a group: message_bot unavailable naming handoff (B2).
        let mut k = knobs(&fx);
        k.thread = fx.group_thread.clone();
        k.run_id = fx.run_g.clone();
        k.attempt = fx.attempt_g.clone();
        k.group_id = Some(fx.group.clone());
        let grouped = build_only(&pool, &fx, &k).await;
        assert!(!grouped.is_offered("message_bot"));
        assert_eq!(
            grouped.unavailable_reasons.get("message_bot").map(String::as_str),
            Some("message_bot is not available in group threads. Use handoff_to_bot with the group_id and the member's bot_id instead.")
        );
        assert!(grouped.is_offered("handoff_to_bot"));
        // Unnamed group send: handoff turned off, short message_bot reason.
        let mut k2 = k.clone();
        k2.group_reply_optional = true;
        let optional = build_only(&pool, &fx, &k2).await;
        assert_eq!(
            optional.unavailable_reasons.get("message_bot").map(String::as_str),
            Some("message_bot is not available in group threads.")
        );
        assert_eq!(
            optional.unavailable_reasons.get("handoff_to_bot").map(String::as_str),
            Some("handoff_to_bot is turned off for this bot.")
        );
        // Private member chat: handoff and post hidden.
        let mut k = knobs(&fx);
        k.private_member = Some(fx.user.clone());
        let private = build_only(&pool, &fx, &k).await;
        assert!(private.is_offered("message_bot"));
        assert!(!private.is_offered("handoff_to_bot"));
        assert!(!private.is_offered("post_to_group"));
        // Background run: none of the three, with the background reason.
        let mut k = knobs(&fx);
        k.trigger = "tickets".to_owned();
        let background = build_only(&pool, &fx, &k).await;
        for name in ["message_bot", "handoff_to_bot", "post_to_group"] {
            assert!(!background.is_offered(name), "{name} hidden in background");
            assert_eq!(
                background.unavailable_reasons.get(name).map(String::as_str),
                Some(format!("{name} is not available in a background run.").as_str()),
                "{name} reason"
            );
        }
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn message_bot_tool_happy_and_validations() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "toolmsg").await;
        let (executor, _ctx) = make_executor(&pool, &fx, &knobs(&fx)).await;
        let outcome = executor
            .execute(call(
                "message_bot",
                json!({ "bot_id": fx.bot_b, "message": "the numbers", "intent": "question" }),
            ))
            .await
            .unwrap();
        assert_eq!(outcome.value["ok"], true, "{}", outcome.value);
        assert_eq!(outcome.value["botId"], fx.bot_b);
        assert_eq!(outcome.value["name"], "Beta");
        assert!(outcome.value["note"].as_str().unwrap().contains("queued a run"));
        let in_b = sqlx::query_scalar::<_, i64>(
            r#"SELECT count(*) FROM messages WHERE "threadId" = $1"#,
        )
        .bind(&fx.thread_b)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(in_b, 1);

        let empty = executor.execute(call("message_bot", json!({ "bot_id": fx.bot_b, "message": "  " }))).await.unwrap();
        assert_eq!(error_text(&empty.value), "message is required");
        let long = executor
            .execute(call("message_bot", json!({ "bot_id": fx.bot_b, "message": "x".repeat(8001) })))
            .await
            .unwrap();
        assert!(error_text(&long.value).contains("exceeds the 8000 character limit"));
        // Schema violations stop at the executor gate with the
        // invalid-arguments failure (the handler's own file
        // checks stay as the second line).
        let bad_files = executor
            .execute(call("message_bot", json!({ "bot_id": fx.bot_b, "message": "m", "files": "a.txt" })))
            .await;
        match bad_files {
            Err(ToolError::Failed(message)) => assert!(message.starts_with("Tool arguments are invalid"), "{message}"),
            other => panic!("expected schema failure, got {other:?}"),
        }
        let many = executor
            .execute(call(
                "message_bot",
                json!({ "bot_id": fx.bot_b, "message": "m", "files": ["a", "b", "c", "d", "e"] }),
            ))
            .await;
        match many {
            Err(ToolError::Failed(message)) => assert!(message.starts_with("Tool arguments are invalid"), "{message}"),
            other => panic!("expected schema failure, got {other:?}"),
        }
        let files = executor
            .execute(call(
                "message_bot",
                json!({ "bot_id": fx.bot_b, "message": "m", "files": ["a.txt"] }),
            ))
            .await
            .unwrap();
        assert_eq!(error_text(&files.value), "files can't be sent yet. Nothing was sent.");
        let unknown = executor
            .execute(call("message_bot", json!({ "bot_id": "missing", "message": "m" })))
            .await
            .unwrap();
        assert!(error_text(&unknown.value).starts_with("no bot found with that id or name."));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn handoff_inside_group_ends_the_turn() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "toolhoff").await;
        let mut k = knobs(&fx);
        k.thread = fx.group_thread.clone();
        k.run_id = fx.run_g.clone();
        k.attempt = fx.attempt_g.clone();
        k.group_id = Some(fx.group.clone());
        let (executor, _ctx) = make_executor(&pool, &fx, &k).await;
        let outcome = executor
            .execute(call(
                "handoff_to_bot",
                json!({ "bot_id": fx.bot_b, "message": "your stage now" }),
            ))
            .await
            .unwrap();
        assert_eq!(outcome.value["ok"], true, "{}", outcome.value);
        assert_eq!(outcome.value["groupId"], fx.group);
        assert!(outcome.value["note"].as_str().unwrap().contains("End this turn"));
        // The next tool call is refused (B26/T1-5).
        let next = executor.execute(call("message_bot", json!({ "bot_id": fx.bot_b, "message": "more" }))).await;
        match next {
            Err(ToolError::Refused { code, .. }) => assert_eq!(code, "stage_handed_off"),
            other => panic!("expected handed-off refusal, got {other:?}"),
        }
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn handoff_requires_group_and_post_happy() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "toolpost").await;
        let (executor, _ctx) = make_executor(&pool, &fx, &knobs(&fx)).await;
        let no_group = executor
            .execute(call("handoff_to_bot", json!({ "bot_id": fx.bot_b, "message": "m" })))
            .await
            .unwrap();
        assert_eq!(error_text(&no_group.value), "group_id is required outside a group chat");
        let posted = executor
            .execute(call(
                "post_to_group",
                json!({ "group_id": fx.group, "message": "hello group" }),
            ))
            .await
            .unwrap();
        assert_eq!(posted.value["ok"], true, "{}", posted.value);
        assert_eq!(posted.value["group"], "Team");
        assert_eq!(posted.value["note"], "Posted in Team. It started no member.");
        let in_group = sqlx::query_scalar::<_, i64>(
            r#"SELECT count(*) FROM messages WHERE "threadId" = $1"#,
        )
        .bind(&fx.group_thread)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(in_group, 1);
        let missing = executor
            .execute(call("post_to_group", json!({ "group_name": "Nope", "message": "m" })))
            .await
            .unwrap();
        assert_eq!(error_text(&missing.value), "no group named \"Nope\". Nothing was posted.");
        let files = executor
            .execute(call(
                "post_to_group",
                json!({ "group_id": fx.group, "message": "m", "files": ["x.txt"] }),
            ))
            .await
            .unwrap();
        assert_eq!(error_text(&files.value), "files can't be sent yet. Nothing was posted.");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn private_chat_stays_for_group_tools() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "toolpriv").await;
        let mut k = knobs(&fx);
        k.private_member = Some(fx.user.clone());
        let (executor, _ctx) = make_executor(&pool, &fx, &k).await;
        // Offers already hide them; the handler refuses when called anyway.
        let post = executor
            .execute(call("post_to_group", json!({ "group_id": fx.group, "message": "m" })))
            .await;
        match post {
            Err(ToolError::Refused { .. }) => {}
            Ok(outcome) => {
                assert!(error_text(&outcome.value).contains("member's private chat"));
            }
            Err(other) => panic!("unexpected: {other:?}"),
        }
    })
    .await;
}
