//! TOOL-39 step A gated PG acceptance: the origin
//! loader + resolver composition and the fenced
//! `run.started` append.

use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool, Row};

use rakazo_core::run_origin::{OriginDecision, resolve_origin};
use rakazo_db::run_history::RunWrite;
use rakazo_db::run_start::{OriginRunRef, append_run_started, load_origin_steps};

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
    seq: i64,
}

async fn seed(pool: &PgPool, tag: &str) -> Fx {
    let run = nonce();
    let fx = Fx {
        org: format!("org_{tag}_{run}"),
        user: format!("user_{tag}_{run}"),
        space: format!("space_{tag}_{run}"),
        bot: format!("bot_{tag}_{run}"),
        thread: format!("thread_{tag}_{run}"),
        seq: 0,
    };
    sqlx::query(r#"INSERT INTO "organization" (id, slug, name, "createdAt") VALUES ($1, $1, $1, now())"#)
        .bind(&fx.org).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO "user" (id, email, name, "createdAt", "updatedAt") VALUES ($1, $2, $1, now(), now())"#)
        .bind(&fx.user).bind(format!("{}@example.test", fx.user)).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO spaces (id, "organizationId", name) VALUES ($1, $2, 'S')"#)
        .bind(&fx.space).bind(&fx.org).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO "member" (id, "organizationId", "userId", role, "createdAt") VALUES ($1, $2, $3, 'owner', now())"#)
        .bind(format!("member_{}", fx.user)).bind(&fx.org).bind(&fx.user).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "createdAt", "updatedAt") VALUES ($1, $2, $3, 'B', 'blue', 'shared', now(), now())"#)
        .bind(&fx.bot).bind(&fx.space).bind(&fx.user).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO threads (id, "spaceId", "userId", "botId", "createdAt") VALUES ($1, $2, $3, $4, now())"#)
        .bind(&fx.thread).bind(&fx.space).bind(&fx.user).bind(&fx.bot).execute(pool).await.unwrap();
    fx
}

#[allow(clippy::too_many_arguments)]
async fn insert_run(
    pool: &PgPool,
    fx: &Fx,
    id: &str,
    trigger: &str,
    status: &str,
    delegated_from: Option<&str>,
    source_message_id: Option<&str>,
    thread_id: &str,
    space_id: &str,
) {
    let task = format!("task_{id}");
    sqlx::query(r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "createdAt", "updatedAt") VALUES ($1, $2, $3, $4, $5, 'work', 'running', now(), now()) ON CONFLICT (id) DO NOTHING"#)
        .bind(&task).bind(space_id).bind(&fx.bot).bind(thread_id).bind(&fx.user)
        .execute(pool).await.unwrap();
    sqlx::query(
        r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId", status, trigger,
             "delegatedFromRunId", "sourceMessageId", "leaseOwner", "leaseFence", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, 'worker-test', 7, now(), now())"#,
    )
    .bind(id)
    .bind(space_id)
    .bind(&fx.bot)
    .bind(thread_id)
    .bind(&task)
    .bind(&fx.user)
    .bind(status)
    .bind(trigger)
    .bind(delegated_from)
    .bind(source_message_id)
    .execute(pool)
    .await
    .unwrap();
}

async fn insert_message(
    pool: &PgPool,
    fx: &mut Fx,
    run_id: Option<&str>,
    role: &str,
    blocks: Value,
) -> String {
    fx.seq += 1;
    let id = format!("msg_{}_{}", nonce(), fx.seq);
    sqlx::query(
        r#"INSERT INTO messages (id, "threadId", seq, role, blocks, "botId", "authorUserId", "runId", "searchTokens", "createdAt")
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8, ARRAY[]::int[], now())"#,
    )
    .bind(&id)
    .bind(&fx.thread)
    .bind(fx.seq)
    .bind(role)
    .bind(&blocks)
    .bind(&fx.bot)
    .bind(&fx.user)
    .bind(run_id)
    .execute(pool)
    .await
    .unwrap();
    id
}

async fn decide(
    conn: &mut PgConnection,
    fx: &Fx,
    trigger: &str,
    delegated_from: &str,
) -> (Vec<rakazo_core::run_origin::OriginStep>, OriginDecision) {
    let steps = load_origin_steps(
        conn,
        None,
        &OriginRunRef {
            bot_id: &fx.bot,
            space_id: &fx.space,
            user_id: &fx.user,
            delegated_from,
        },
    )
    .await
    .unwrap();
    let decision = resolve_origin(trigger, Some(delegated_from), &steps);
    (steps, decision)
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_origin_valid_one_step() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let mut fx = seed(&pool, "origvalid").await;
        let source = insert_message(&pool, &mut fx, None, "user", json!([{"kind": "text", "text": "hi"}])).await;
        let origin_id = format!("run_orig_{}", nonce());
        insert_run(&pool, &fx, &origin_id, "user", "completed", None, Some(&source), &fx.thread.clone(), &fx.space.clone()).await;
        let mut conn = pool.acquire().await.unwrap();
        let (steps, decision) = decide(&mut conn, &fx, "helper_result", &origin_id).await;
        assert_eq!(decision, OriginDecision::Origin(0));
        assert_eq!(steps[0].id, origin_id);
        assert!(steps[0].has_source_message);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_origin_two_steps_ok_three_refused() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let mut fx = seed(&pool, "origchain").await;
        let source = insert_message(&pool, &mut fx, None, "user", json!([{"kind": "text", "text": "hi"}])).await;
        let user_run = format!("run_u_{}", nonce());
        let helper1 = format!("run_h1_{}", nonce());
        let helper2 = format!("run_h2_{}", nonce());
        insert_run(&pool, &fx, &user_run, "user", "completed", None, Some(&source), &fx.thread.clone(), &fx.space.clone()).await;
        insert_run(&pool, &fx, &helper1, "helper", "completed", Some(&user_run), None, &fx.thread.clone(), &fx.space.clone()).await;
        insert_run(&pool, &fx, &helper2, "helper", "completed", Some(&helper1), None, &fx.thread.clone(), &fx.space.clone()).await;
        let mut conn = pool.acquire().await.unwrap();
        // Delegated-from helper1: helper1 -> user resolves at depth 1.
        let (steps, decision) = decide(&mut conn, &fx, "helper_result", &helper1).await;
        assert_eq!(decision, OriginDecision::Origin(1), "steps: {steps:?}");
        assert_eq!(steps[1].id, user_run);
        // Delegated-from helper2 needs a third step: refused.
        let (_steps, decision) = decide(&mut conn, &fx, "helper_result", &helper2).await;
        assert_eq!(decision, OriginDecision::Refused);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_origin_cross_space_and_missing_refused() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let mut fx = seed(&pool, "origspace").await;
        let source = insert_message(&pool, &mut fx, None, "user", json!([{"kind": "text", "text": "hi"}])).await;
        let other_space = format!("space_other_{}", nonce());
        sqlx::query(r#"INSERT INTO spaces (id, "organizationId", name) VALUES ($1, $2, 'S')"#)
            .bind(&other_space).bind(&fx.org).execute(&pool).await.unwrap();
        let origin_id = format!("run_xspace_{}", nonce());
        insert_run(&pool, &fx, &origin_id, "user", "completed", None, Some(&source), &fx.thread.clone(), &other_space).await;
        let mut conn = pool.acquire().await.unwrap();
        let (steps, decision) = decide(&mut conn, &fx, "helper_result", &origin_id).await;
        assert!(!steps[0].present);
        assert_eq!(decision, OriginDecision::Refused);
        let (_steps, decision) = decide(&mut conn, &fx, "helper", "run_missing_entirely").await;
        assert_eq!(decision, OriginDecision::Refused);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_origin_cancelled_needs_typed_answer() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let mut fx = seed(&pool, "origcancel").await;
        let source = insert_message(&pool, &mut fx, None, "user", json!([{"kind": "text", "text": "hi"}])).await;
        let origin_id = format!("run_cancel_{}", nonce());
        insert_run(&pool, &fx, &origin_id, "user", "cancelled", None, Some(&source), &fx.thread.clone(), &fx.space.clone()).await;
        let mut conn = pool.acquire().await.unwrap();
        let (steps, decision) = decide(&mut conn, &fx, "helper_result", &origin_id).await;
        assert!(steps[0].cancelled && !steps[0].has_typed_answer);
        assert_eq!(decision, OriginDecision::Refused);
        insert_message(
            &pool,
            &mut fx,
            Some(&origin_id),
            "bot",
            json!([{"kind": "ask", "status": "answered", "answerMessageId": "m_typed", "answer": "second"}]),
        )
        .await;
        let (steps, decision) = decide(&mut conn, &fx, "helper_result", &origin_id).await;
        assert!(steps[0].has_typed_answer);
        assert_eq!(decision, OriginDecision::Origin(0));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_origin_group_without_bot_refused() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let mut fx = seed(&pool, "origgroup").await;
        let group_id = format!("group_{}", nonce());
        sqlx::query(r#"INSERT INTO chat_groups (id, "spaceId", "userId", name, "createdAt", "updatedAt") VALUES ($1, $2, $3, 'G', now(), now())"#)
            .bind(&group_id).bind(&fx.space).bind(&fx.user).execute(&pool).await.unwrap();
        let group_thread = format!("thread_group_{}", nonce());
        sqlx::query(r#"INSERT INTO threads (id, "spaceId", "userId", "groupId", "createdAt") VALUES ($1, $2, $3, $4, now())"#)
            .bind(&group_thread).bind(&fx.space).bind(&fx.user).bind(&group_id).execute(&pool).await.unwrap();
        let source = insert_message(&pool, &mut fx, None, "user", json!([{"kind": "text", "text": "hi"}])).await;
        let origin_id = format!("run_group_{}", nonce());
        insert_run(&pool, &fx, &origin_id, "user", "completed", None, Some(&source), &group_thread, &fx.space.clone()).await;
        let mut conn = pool.acquire().await.unwrap();
        let (steps, decision) = decide(&mut conn, &fx, "helper_result", &origin_id).await;
        assert!(steps[0].group_invalid, "bot is not a group member");
        assert_eq!(decision, OriginDecision::Refused);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_run_started_appended_once_per_claim() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "started").await;
        let run_id = format!("run_started_{}", nonce());
        insert_run(&pool, &fx, &run_id, "user", "running", None, None, &fx.thread.clone(), &fx.space.clone()).await;
        sqlx::query(r#"INSERT INTO rakazo_runs (run_id, bot_id, thread_id, prompt, status, status_history, task_id, space_id, user_id, created_at, updated_at, trigger) VALUES ($1, $2, $3, 'work', 'running', '["running"]'::jsonb, $4, $5, $6, now(), now(), 'user')"#)
            .bind(&run_id).bind(&fx.bot).bind(&fx.thread).bind(format!("task_{run_id}")).bind(&fx.space).bind(&fx.user)
            .execute(&pool).await.unwrap();
        let payload = json!({"trigger": "user", "userId": fx.user, "routineId": null});
        let write = RunWrite {
            run_id: &run_id,
            space_id: &fx.space,
            thread_id: &fx.thread,
            bot_id: &fx.bot,
            lease: Some(("worker-test", 7)),
        };
        append_run_started(&pool, None, &write, &payload).await.unwrap();
        let row = sqlx::query(
            r#"SELECT type, payload FROM events WHERE "runId" = $1 AND type = 'run.started'"#,
        )
        .bind(&run_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        let stored: Value = row.get("payload");
        assert_eq!(stored["trigger"], "user");
        assert_eq!(stored["userId"], fx.user);
        assert!(stored["routineId"].is_null());
        // A stale lease cannot append.
        let stale = RunWrite { lease: Some(("other-worker", 3)), ..write.clone() };
        assert!(append_run_started(&pool, None, &stale, &payload).await.is_err());
    })
    .await;
}
