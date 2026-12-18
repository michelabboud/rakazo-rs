#![allow(dead_code, clippy::too_many_arguments, clippy::redundant_closure)]

//! TOOL-35 gated PG acceptance: `threads/react`,
//! `threads/skipImage` and `threads/followUp` over Postgres
//! (plan cases 1–8, the TS route cases for teaching, and the
//! takeover hand-back core).

use std::collections::HashMap;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

use rakazo_api::auth_guard::{ActorContext, ActorResolver, SignedInGuard};
use rakazo_api::rpc_reactions_pg::{router_with_guard, state_for};
use rakazo_contracts::ids::Actor;
use rakazo_db::run_input::{PauseInput, RunLeaseRef, pause_run_in};

#[path = "../src/pg_test_schema.rs"]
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

/// Plaintext content keys and the scripted runtime: `mayStartTurn`
/// then turns only on teaching, exactly as the TS route test
/// mocks `modelSetup`.
async fn with_database<F, Fut>(exercise: F)
where
    F: FnOnce(PgPool) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let _ = test_url();
    unsafe {
        std::env::remove_var("ENCRYPTION_KEY");
        std::env::remove_var("ENCRYPTION_MASTER_KEYS");
        std::env::set_var("AGENT_RUNTIME", "scripted");
    }
    pg_test_schema::with_schema(move |pool| exercise(pool)).await;
}

struct Fx {
    org: String,
    user: String,
    other: String,
    space: String,
    bot: String,
    bot2: String,
    thread: String,
}

async fn add_user(pool: &PgPool, user: &str) {
    sqlx::query(
        r#"INSERT INTO "user" (id, email, name, "createdAt", "updatedAt") VALUES ($1, $2, $1, now(), now())"#,
    )
    .bind(user)
    .bind(format!("{user}@example.test"))
    .execute(pool)
    .await
    .unwrap();
}

async fn add_member(pool: &PgPool, org: &str, user: &str, space: &str) {
    sqlx::query(r#"INSERT INTO "member" (id, "organizationId", "userId", role, "createdAt") VALUES ($1, $2, $3, 'member', now())"#)
        .bind(format!("member_{user}")).bind(org).bind(user).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", role, "createdAt") VALUES ($1, $2, $3, $4, 'member', now())"#)
        .bind(format!("sm_{user}")).bind(space).bind(org).bind(user).execute(pool).await.unwrap();
}

async fn seed(pool: &PgPool, tag: &str) -> Fx {
    let run = nonce();
    let fx = Fx {
        org: format!("org_{tag}_{run}"),
        user: format!("user_{tag}_{run}"),
        other: format!("other_{tag}_{run}"),
        space: format!("space_{tag}_{run}"),
        bot: format!("bot_{tag}_{run}"),
        bot2: format!("bot2_{tag}_{run}"),
        thread: format!("thread_{tag}_{run}"),
    };
    sqlx::query(r#"INSERT INTO "organization" (id, slug, name, "createdAt") VALUES ($1, $1, $1, now())"#)
        .bind(&fx.org).execute(pool).await.unwrap();
    add_user(pool, &fx.user).await;
    add_user(pool, &fx.other).await;
    sqlx::query(r#"INSERT INTO spaces (id, "organizationId", name) VALUES ($1, $2, 'S')"#)
        .bind(&fx.space).bind(&fx.org).execute(pool).await.unwrap();
    add_member(pool, &fx.org, &fx.user, &fx.space).await;
    add_member(pool, &fx.org, &fx.other, &fx.space).await;
    for bot in [&fx.bot, &fx.bot2] {
        sqlx::query(r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "createdAt", "updatedAt") VALUES ($1, $2, $3, 'B', 'blue', 'shared', now(), now())"#)
            .bind(bot).bind(&fx.space).bind(&fx.user).execute(pool).await.unwrap();
    }
    // Counters start high so seeded seqs never meet allocated ones.
    sqlx::query(r#"INSERT INTO threads (id, "spaceId", "userId", "botId", "nextMessageSeq", "nextEventSeq", "createdAt") VALUES ($1, $2, $3, $4, 1000, 1000, now())"#)
        .bind(&fx.thread).bind(&fx.space).bind(&fx.user).bind(&fx.bot).execute(pool).await.unwrap();
    fx
}

/// A group with `bots` in the given join order and its thread.
async fn seed_group(pool: &PgPool, fx: &Fx, bots: &[&str]) -> (String, String) {
    let run = nonce();
    let group = format!("group_{run}");
    let thread = format!("gthread_{run}");
    sqlx::query(r#"INSERT INTO chat_groups (id, "spaceId", "userId", name, "createdAt", "updatedAt") VALUES ($1, $2, $3, 'Group', now(), now())"#)
        .bind(&group).bind(&fx.space).bind(&fx.user).execute(pool).await.unwrap();
    for (index, bot) in bots.iter().enumerate() {
        sqlx::query(r#"INSERT INTO chat_group_members (id, "groupId", "botId", "createdAt") VALUES ($1, $2, $3, now() - ($4 || ' seconds')::interval)"#)
            .bind(format!("gm_{group}_{bot}"))
            .bind(&group)
            .bind(bot)
            .bind((bots.len() - index).to_string())
            .execute(pool)
            .await
            .unwrap();
    }
    sqlx::query(r#"INSERT INTO threads (id, "spaceId", "userId", "groupId", "nextMessageSeq", "nextEventSeq", "createdAt") VALUES ($1, $2, $3, $4, 1000, 1000, now())"#)
        .bind(&thread).bind(&fx.space).bind(&fx.user).bind(&group).execute(pool).await.unwrap();
    (group, thread)
}

#[allow(clippy::too_many_arguments)]
async fn add_message(
    pool: &PgPool,
    thread: &str,
    seq: i32,
    role: &str,
    bot_id: Option<&str>,
    author: Option<&str>,
    blocks: Value,
    run_id: Option<&str>,
    reply_to: Option<&str>,
    client_nonce: Option<&str>,
) -> String {
    let id = format!("msg_{}_{}", nonce(), seq);
    sqlx::query(
        r#"INSERT INTO messages (id, "threadId", seq, role, blocks, "botId", "authorUserId", "runId", "replyToMessageId", "clientNonce", "createdAt")
           VALUES ($1, $2, $3, $4, $5::jsonb, $6, $7, $8, $9, $10, now())"#,
    )
    .bind(&id)
    .bind(thread)
    .bind(seq)
    .bind(role)
    .bind(blocks.to_string())
    .bind(bot_id)
    .bind(author)
    .bind(run_id)
    .bind(reply_to)
    .bind(client_nonce)
    .execute(pool)
    .await
    .unwrap();
    id
}

/// One canonical run (plus mirror and attempt) in a thread.
async fn add_run(
    pool: &PgPool,
    fx: &Fx,
    thread: &str,
    bot: &str,
    user: &str,
    status: &str,
    trigger: &str,
) -> String {
    let run = nonce();
    let task = format!("task_{run}");
    let run_id = format!("run_{run}");
    sqlx::query(r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "createdAt", "updatedAt") VALUES ($1, $2, $3, $4, $5, 'work', $6, now(), now())"#)
        .bind(&task).bind(&fx.space).bind(bot).bind(thread).bind(user).bind(status)
        .execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId", status, trigger, "createdAt", "updatedAt") VALUES ($1, $2, $3, $4, $5, $6, $7, $8, now(), now())"#)
        .bind(&run_id).bind(&fx.space).bind(bot).bind(thread).bind(&task).bind(user).bind(status).bind(trigger)
        .execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO rakazo_runs (run_id, bot_id, thread_id, prompt, status, status_history, task_id, space_id, user_id, created_at, updated_at, trigger) VALUES ($1, $2, $3, 'work', $4, $5::jsonb, $6, $7, $8, now(), now(), $9)"#)
        .bind(&run_id).bind(bot).bind(thread).bind(status).bind(json!([status]).to_string())
        .bind(&task).bind(&fx.space).bind(user).bind(trigger)
        .execute(pool).await.unwrap();
    run_id
}

fn actor(user: &str, space: &str) -> Actor {
    Actor {
        user_id: rakazo_contracts::ids::Id::new(user.to_owned()).unwrap(),
        space_id: rakazo_contracts::ids::Id::new(space.to_owned()).unwrap(),
        email: format!("{user}@example.test"),
        is_deployment_owner: false,
    }
}

fn mount(pool: &PgPool, actors: Vec<(&str, Actor)>) -> axum::Router {
    let mut tokens = HashMap::new();
    for (token, actor) in actors {
        tokens.insert(
            token.to_owned(),
            ActorContext {
                actor,
                session_id: Some("session_1".into()),
                space_paused: Some(false),
                user_labs: vec![],
                browser_session_cookie: None,
                native_session_id: None,
            },
        );
    }
    let guard = SignedInGuard::new(ActorResolver::static_map(tokens));
    router_with_guard(state_for(pool.clone(), None), guard)
}

async fn post(
    app: &axum::Router,
    token: Option<&str>,
    uri: &str,
    space: &str,
    body: Value,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", "application/json")
        .header("x-rakazo-space-id", space);
    if let Some(token) = token {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    let response = app
        .clone()
        .oneshot(builder.body(Body::from(body.to_string())).expect("request builds"))
        .await
        .expect("router responds");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read body");
    let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    // oRPC success envelopes unwrap to their `json` payload;
    // error bodies already carry code/message at the top level.
    let value = value.get("json").cloned().unwrap_or(value);
    (status, value)
}

fn react_body(bot: &str, message_id: &str, nonce_value: &str) -> Value {
    json!({
        "botId": bot,
        "messageId": message_id,
        "reaction": "👍",
        "clientNonce": nonce_value,
    })
}

/// Case 1: the same nonce twice writes one reaction and starts
/// one turn; the retry answers with no runs.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn reaction_nonce_replay_writes_once() {
    with_database(|pool| async move {
        let fx = seed(&pool, "nonce").await;
        let bot_msg = add_message(
            &pool, &fx.thread, 1, "bot", Some(&fx.bot), None,
            json!([{"kind": "text", "text": "hi"}]), None, None, None,
        )
        .await;
        let app = mount(&pool, vec![("tok", actor(&fx.user, &fx.space))]);
        let body = react_body(&fx.bot, &bot_msg, "nonce-a");
        let (status, value) = post(&app, Some("tok"), "/rpc/threads/react", &fx.space, body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{value}");
        let run_ids = value["runIds"].as_array().expect("runIds").clone();
        assert_eq!(run_ids.len(), 1, "{value}");
        let (status, value) = post(&app, Some("tok"), "/rpc/threads/react", &fx.space, body).await;
        assert_eq!(status, StatusCode::OK, "{value}");
        assert_eq!(value["runIds"].as_array().unwrap().len(), 0, "{value}");
        let reactions: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM messages WHERE "threadId" = $1 AND "clientNonce" = 'nonce-a'"#,
        )
        .bind(&fx.thread)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(reactions, 1);
        let runs: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM runs WHERE "threadId" = $1 AND trigger = 'reaction'"#,
        )
        .bind(&fx.thread)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(runs, 1);
    })
    .await;
}

/// Case 2: a reaction to an older message, with a plain message
/// after it, is saved but starts no turn.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn reaction_to_older_message_starts_no_turn() {
    with_database(|pool| async move {
        let fx = seed(&pool, "older").await;
        let bot_msg = add_message(
            &pool, &fx.thread, 1, "bot", Some(&fx.bot), None,
            json!([{"kind": "text", "text": "hi"}]), None, None, None,
        )
        .await;
        add_message(
            &pool, &fx.thread, 2, "user", None, Some(&fx.user),
            json!([{"kind": "text", "text": "later"}]), None, None, None,
        )
        .await;
        let app = mount(&pool, vec![("tok", actor(&fx.user, &fx.space))]);
        let (status, value) = post(
            &app, Some("tok"), "/rpc/threads/react", &fx.space,
            react_body(&fx.bot, &bot_msg, "nonce-b"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{value}");
        assert_eq!(value["runIds"].as_array().unwrap().len(), 0, "{value}");
        let saved: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM messages WHERE "threadId" = $1 AND "clientNonce" = 'nonce-b'"#,
        )
        .bind(&fx.thread)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(saved, 1);
    })
    .await;
}

/// Case 3: a second reaction while the first reaction's run
/// still holds the chat starts nothing; once that run is
/// cancelled, the cooldown no longer blocks a new turn.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn reaction_cooldown_and_cancelled_first_run() {
    with_database(|pool| async move {
        let fx = seed(&pool, "cool").await;
        let bot_msg = add_message(
            &pool, &fx.thread, 1, "bot", Some(&fx.bot), None,
            json!([{"kind": "text", "text": "hi"}]), None, None, None,
        )
        .await;
        let app = mount(&pool, vec![("tok", actor(&fx.user, &fx.space))]);
        let (status, value) = post(
            &app, Some("tok"), "/rpc/threads/react", &fx.space,
            react_body(&fx.bot, &bot_msg, "nonce-c1"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{value}");
        let first_run = value["runIds"][0].as_str().unwrap().to_owned();
        let (status, value) = post(
            &app, Some("tok"), "/rpc/threads/react", &fx.space,
            react_body(&fx.bot, &bot_msg, "nonce-c2"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{value}");
        assert_eq!(value["runIds"].as_array().unwrap().len(), 0, "{value}");
        let first_status: String = sqlx::query_scalar(r#"SELECT status FROM runs WHERE id = $1"#)
            .bind(&first_run)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(first_status, "queued");
        sqlx::query(r#"UPDATE runs SET status = 'cancelled' WHERE id = $1"#)
            .bind(&first_run)
            .execute(&pool)
            .await
            .unwrap();
        let (status, value) = post(
            &app, Some("tok"), "/rpc/threads/react", &fx.space,
            react_body(&fx.bot, &bot_msg, "nonce-c3"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{value}");
        let run_ids = value["runIds"].as_array().unwrap();
        assert_eq!(run_ids.len(), 1, "{value}");
        assert_ne!(run_ids[0].as_str().unwrap(), first_run);
    })
    .await;
}

/// Seed a leased run paused on `blocks`; returns (run id, card
/// message id).
async fn seed_waiting(pool: &PgPool, fx: &Fx, user: &str, blocks: Vec<Value>) -> (String, String) {
    let run = nonce();
    let task = format!("task_{run}");
    let run_id = format!("run_{run}");
    let attempt_id = format!("attempt_{run}");
    sqlx::query(r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "createdAt", "updatedAt") VALUES ($1, $2, $3, $4, $5, 'work', 'running', now(), now())"#)
        .bind(&task).bind(&fx.space).bind(&fx.bot).bind(&fx.thread).bind(user)
        .execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId", status, trigger, "leaseOwner", "leaseFence", "createdAt", "updatedAt") VALUES ($1, $2, $3, $4, $5, $6, 'running', 'user', 'worker-test', 7, now(), now())"#)
        .bind(&run_id).bind(&fx.space).bind(&fx.bot).bind(&fx.thread).bind(&task).bind(user)
        .execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO attempts (id, "runId", fence, status, "startedAt") VALUES ($1, $2, 7, 'running', now())"#)
        .bind(&attempt_id).bind(&run_id).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO rakazo_runs (run_id, bot_id, thread_id, prompt, status, status_history, task_id, space_id, user_id, created_at, updated_at, trigger) VALUES ($1, $2, $3, 'work', 'running', '["running"]'::jsonb, $4, $5, $6, now(), now(), 'user')"#)
        .bind(&run_id).bind(&fx.bot).bind(&fx.thread).bind(&task).bind(&fx.space).bind(user)
        .execute(pool).await.unwrap();
    let mut tx = pool.begin().await.unwrap();
    pause_run_in(
        &mut tx,
        None,
        PauseInput {
            space_id: &fx.space,
            thread_id: &fx.thread,
            bot_id: &fx.bot,
            run_id: &run_id,
            attempt_id: Some(&attempt_id),
            lease: RunLeaseRef {
                owner: "worker-test",
                fence: 7,
            },
            blocks,
            offered_actions: None,
            request_thread_id: None,
        },
        None,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let card: String = sqlx::query_scalar(
        r#"SELECT id FROM messages WHERE "threadId" = $1 AND role = 'bot' ORDER BY seq DESC LIMIT 1"#,
    )
    .bind(&fx.thread)
    .fetch_one(pool)
    .await
    .unwrap();
    (run_id, card)
}

async fn run_status(pool: &PgPool, run_id: &str) -> String {
    sqlx::query_scalar(r#"SELECT status FROM runs WHERE id = $1"#)
        .bind(run_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Case 4: a thumbs-up from another person does not answer the
/// pending question; the asked person's thumbs-up answers it.
/// Case 5 seeds its approval card the same way.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn thumbs_answer_only_for_the_asked_person() {
    with_database(|pool| async move {
        let fx = seed(&pool, "asked").await;
        let (run_id, card) = seed_waiting(
            &pool, &fx, &fx.user,
            vec![json!({"kind": "ask", "text": "Pick one", "status": "pending", "actions": [
                {"id": "choice-1", "label": "One"},
                {"id": "choice-2", "label": "Two"},
            ]})],
        )
        .await;
        let app = mount(
            &pool,
            vec![
                ("owner-tok", actor(&fx.user, &fx.space)),
                ("other-tok", actor(&fx.other, &fx.space)),
            ],
        );
        let (status, value) = post(
            &app, Some("other-tok"), "/rpc/threads/react", &fx.space,
            react_body(&fx.bot, &card, "nonce-other"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{value}");
        assert_eq!(run_status(&pool, &run_id).await, "waiting_input");
        let (status, value) = post(
            &app, Some("owner-tok"), "/rpc/threads/react", &fx.space,
            react_body(&fx.bot, &card, "nonce-owner"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{value}");
        let run_ids = value["runIds"].as_array().unwrap();
        assert!(run_ids.iter().any(|id| id.as_str() == Some(run_id.as_str())), "{value}");
        assert_eq!(run_status(&pool, &run_id).await, "queued");
        let blocks: Value = sqlx::query_scalar(r#"SELECT blocks FROM messages WHERE id = $1"#)
            .bind(&card)
            .fetch_one(&pool)
            .await
            .unwrap();
        let ask = blocks.as_array().unwrap()[0].clone();
        assert_eq!(ask["status"], "answered", "{ask}");
        assert_eq!(ask["answer"], "yes", "{ask}");
    })
    .await;
}

/// Case 5: a thumbs-up to an approval card approves nothing.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn thumbs_up_does_not_answer_approval_card() {
    with_database(|pool| async move {
        let fx = seed(&pool, "appr").await;
        let effect_id = format!("eff_{}", nonce());
        let (run_id, card) = seed_waiting(
            &pool, &fx, &fx.user,
            vec![json!({"kind": "ask", "text": "Approve?", "status": "pending", "approvalEffectId": effect_id, "actions": [
                {"id": "allow", "label": "Allow"},
                {"id": "deny", "label": "Deny"},
            ]})],
        )
        .await;
        sqlx::query(
            r#"INSERT INTO external_effects
                 (id, "spaceId", "runId", kind, "idempotencyKey", status, request, "updatedAt")
               VALUES ($1, $2, $3, 'send_email', $4, 'intended', $5, now())"#,
        )
        .bind(&effect_id)
        .bind(&fx.space)
        .bind(&run_id)
        .bind(format!("{effect_id}-key"))
        .bind(json!({"to": "a@example.test"}))
        .execute(&pool)
        .await
        .unwrap();
        let app = mount(&pool, vec![("owner-tok", actor(&fx.user, &fx.space))]);
        let (status, value) = post(
            &app, Some("owner-tok"), "/rpc/threads/react", &fx.space,
            react_body(&fx.bot, &card, "nonce-appr"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{value}");
        assert_eq!(run_status(&pool, &run_id).await, "waiting_input");
        let effect_status: String = sqlx::query_scalar(
            r#"SELECT status FROM external_effects WHERE id = $1"#,
        )
        .bind(&effect_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(effect_status, "intended");
    })
    .await;
}

/// TS route case: while the bot is being taught, the reaction
/// is saved but starts no turn; the follow-up refuses.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn teaching_saves_reaction_without_turn_and_refuses_follow_up() {
    with_database(|pool| async move {
        let fx = seed(&pool, "teach").await;
        let bot_msg = add_message(
            &pool, &fx.thread, 1, "bot", Some(&fx.bot), None,
            json!([{"kind": "text", "text": "hi"}]), None, None, None,
        )
        .await;
        sqlx::query(
            r#"INSERT INTO taught_skills (id, "spaceId", "userId", "botId", name, goal, status, recording, "createdAt", "updatedAt")
               VALUES ($1, $2, $3, $4, 'Skill', 'goal', 'recording', '{}'::jsonb, now(), now())"#,
        )
        .bind(format!("skill_{}", nonce()))
        .bind(&fx.space)
        .bind(&fx.user)
        .bind(&fx.bot)
        .execute(&pool)
        .await
        .unwrap();
        let app = mount(&pool, vec![("tok", actor(&fx.user, &fx.space))]);
        let (status, value) = post(
            &app, Some("tok"), "/rpc/threads/react", &fx.space,
            react_body(&fx.bot, &bot_msg, "nonce-teach"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{value}");
        assert_eq!(value["runIds"].as_array().unwrap().len(), 0, "{value}");
        let saved: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM messages WHERE "threadId" = $1 AND "clientNonce" = 'nonce-teach'"#,
        )
        .bind(&fx.thread)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(saved, 1);
        let (status, value) = post(
            &app, Some("tok"), "/rpc/threads/followUp", &fx.space,
            json!({"botId": fx.bot, "text": "again", "clientNonce": "fu-teach"}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{value}");
        assert_eq!(value["message"], "Stop teaching first", "{value}");
    })
    .await;
}

/// The takeover hand-back: the owner's thumbs-up steers the
/// waiting run, resumes it, and settles its computer card.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn thumbs_up_hands_back_the_screen() {
    with_database(|pool| async move {
        let fx = seed(&pool, "take").await;
        let run_id = add_run(&pool, &fx, &fx.thread, &fx.bot, &fx.user, "waiting_takeover", "user").await;
        let card = add_message(
            &pool, &fx.thread, 1, "bot", Some(&fx.bot), None,
            json!([{"kind": "computer", "state": "Needs you"}]),
            Some(&run_id), None, None,
        )
        .await;
        let app = mount(&pool, vec![("tok", actor(&fx.user, &fx.space))]);
        let (status, value) = post(
            &app, Some("tok"), "/rpc/threads/react", &fx.space,
            react_body(&fx.bot, &card, "nonce-take"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{value}");
        let steering: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM steering_messages WHERE "runId" = $1 AND "claimedAt" IS NULL"#,
        )
        .bind(&run_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(steering, 1);
        assert_eq!(run_status(&pool, &run_id).await, "queued");
        let blocks: Value = sqlx::query_scalar(r#"SELECT blocks FROM messages WHERE id = $1"#)
            .bind(&card)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(blocks.as_array().unwrap()[0]["state"], "Done", "{blocks}");
    })
    .await;
}

/// Case 6: only the picture's author may skip it; a repeat skip
/// changes nothing and appends no event.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn skip_image_only_for_its_author() {
    with_database(|pool| async move {
        let fx = seed(&pool, "skip").await;
        let (group, thread) = seed_group(&pool, &fx, &[&fx.bot, &fx.bot2]).await;
        let message = add_message(
            &pool, &thread, 1, "user", None, Some(&fx.user),
            json!([
                {"kind": "text", "text": "look"},
                {"kind": "image", "artifactId": "art_1"},
            ]),
            None, None, None,
        )
        .await;
        let app = mount(
            &pool,
            vec![
                ("owner-tok", actor(&fx.user, &fx.space)),
                ("other-tok", actor(&fx.other, &fx.space)),
            ],
        );
        let body = json!({
            "groupId": group,
            "messageId": message,
            "artifactId": "art_1",
        });
        let (status, value) = post(&app, Some("other-tok"), "/rpc/threads/skipImage", &fx.space, body.clone()).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{value}");
        assert_eq!(value["message"], "Image attachment not found.", "{value}");
        let (status, value) = post(&app, Some("owner-tok"), "/rpc/threads/skipImage", &fx.space, body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{value}");
        let blocks: Value = sqlx::query_scalar(r#"SELECT blocks FROM messages WHERE id = $1"#)
            .bind(&message)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(blocks.as_array().unwrap()[1]["skipModel"], true, "{blocks}");
        let events: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM events WHERE "threadId" = $1 AND type = 'thread.message.updated'"#,
        )
        .bind(&thread)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(events, 1);
        let (status, value) = post(&app, Some("owner-tok"), "/rpc/threads/skipImage", &fx.space, body).await;
        assert_eq!(status, StatusCode::OK, "{value}");
        let events: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM events WHERE "threadId" = $1 AND type = 'thread.message.updated'"#,
        )
        .bind(&thread)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(events, 1);
    })
    .await;
}

/// Case 7: in a group, a follow-up during another person's run
/// waits unclaimed; with no run working it starts a follow_up
/// run of its own.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn group_follow_up_waits_for_own_run() {
    with_database(|pool| async move {
        let fx = seed(&pool, "gfu").await;
        let (group, thread) = seed_group(&pool, &fx, &[&fx.bot, &fx.bot2]).await;
        let working = add_run(&pool, &fx, &thread, &fx.bot, &fx.user, "running", "user").await;
        let app = mount(
            &pool,
            vec![
                ("owner-tok", actor(&fx.user, &fx.space)),
                ("other-tok", actor(&fx.other, &fx.space)),
            ],
        );
        let (status, value) = post(
            &app, Some("other-tok"), "/rpc/threads/followUp", &fx.space,
            json!({"groupId": group, "text": "my turn next", "clientNonce": "gfu-1"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{value}");
        let unclaimed: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM steering_messages s
               JOIN messages m ON m.id = s."messageId"
               WHERE m."threadId" = $1 AND s."runId" IS NULL AND s."userId" = $2"#,
        )
        .bind(&thread)
        .bind(&fx.other)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(unclaimed, 1);
        let runs: i64 = sqlx::query_scalar(r#"SELECT count(*) FROM runs WHERE "threadId" = $1"#)
            .bind(&thread)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(runs, 1);
        assert_eq!(run_status(&pool, &working).await, "running");
        // Idle group: a follow-up starts its own run.
        let (group2, thread2) = seed_group(&pool, &fx, &[&fx.bot, &fx.bot2]).await;
        let (status, value) = post(
            &app, Some("owner-tok"), "/rpc/threads/followUp", &fx.space,
            json!({"groupId": group2, "text": "hello group", "clientNonce": "gfu-2"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{value}");
        let follow_up_runs: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM runs WHERE "threadId" = $1 AND trigger = 'follow_up'"#,
        )
        .bind(&thread2)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(follow_up_runs, 1);
    })
    .await;
}

/// Case 8: another member's private chat is not reachable.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn private_chat_of_another_member_is_not_found() {
    with_database(|pool| async move {
        let fx = seed(&pool, "priv").await;
        let run = nonce();
        let bot3 = format!("bot3_{run}");
        let thread3 = format!("thread3_{run}");
        sqlx::query(r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "createdAt", "updatedAt") VALUES ($1, $2, $3, 'P', 'blue', 'private', now(), now())"#)
            .bind(&bot3).bind(&fx.space).bind(&fx.other).execute(&pool).await.unwrap();
        sqlx::query(r#"INSERT INTO threads (id, "spaceId", "userId", "memberUserId", "memberBotId", "nextMessageSeq", "nextEventSeq", "createdAt") VALUES ($1, $2, $3, $4, $5, 1000, 1000, now())"#)
            .bind(&thread3).bind(&fx.space).bind(&fx.other).bind(&fx.other).bind(&bot3)
            .execute(&pool).await.unwrap();
        let foreign = add_message(
            &pool, &thread3, 1, "bot", Some(&bot3), None,
            json!([{"kind": "text", "text": "secret"}]), None, None, None,
        )
        .await;
        let app = mount(&pool, vec![("tok", actor(&fx.user, &fx.space))]);
        let (status, value) = post(
            &app, Some("tok"), "/rpc/threads/react", &fx.space,
            react_body(&bot3, &foreign, "nonce-priv"),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{value}");
    })
    .await;
}

/// Bot follow-up: the normal send with trigger `follow_up`,
/// nonce replay writes one message.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn bot_follow_up_sends_with_follow_up_trigger() {
    with_database(|pool| async move {
        let fx = seed(&pool, "bfu").await;
        let app = mount(&pool, vec![("tok", actor(&fx.user, &fx.space))]);
        let body = json!({"botId": fx.bot, "text": "once more", "clientNonce": "fu-once"});
        let (status, value) = post(&app, Some("tok"), "/rpc/threads/followUp", &fx.space, body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{value}");
        let (status, value) = post(&app, Some("tok"), "/rpc/threads/followUp", &fx.space, body).await;
        assert_eq!(status, StatusCode::OK, "{value}");
        let messages: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM messages WHERE "threadId" = $1 AND "clientNonce" = 'fu-once'"#,
        )
        .bind(&fx.thread)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(messages, 1);
        let trigger: Option<String> = sqlx::query_scalar(
            r#"SELECT trigger FROM rakazo_runs WHERE thread_id = $1 ORDER BY created_at DESC LIMIT 1"#,
        )
        .bind(&fx.thread)
        .fetch_optional(&pool)
        .await
        .unwrap();
        assert_eq!(trigger.as_deref(), Some("follow_up"));
    })
    .await;
}


