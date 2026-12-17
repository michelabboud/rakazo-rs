//! TOOL-5 step 7 gated PG acceptance: the approval
//! expiry job (T5-25) — db expire function and the
//! Postgres handler wake.

use std::sync::Arc;

use serde_json::{Value, json};
use sqlx::{PgPool, Row};

use rakazo_adapters::types::AbortSignal;
use rakazo_db::run_input::approval_answers::expire_approval_card;
use rakazo_db::run_input::{PauseInput, RunLeaseRef, pause_run_in};
use rakazo_worker::cleanup::approval_expire_handler_pg;
use rakazo_worker::dispatch::{HandlerOutcome, JobContext};
use rakazo_worker::queue::WorkerQueue;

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
    user: String,
    space: String,
    thread: String,
    run_id: String,
}

async fn seed(pool: &PgPool, tag: &str) -> Fx {
    let run = nonce();
    let fx = Fx {
        user: format!("user_{tag}_{run}"),
        space: format!("space_{tag}_{run}"),
        thread: format!("thread_{tag}_{run}"),
        run_id: format!("run_{tag}_{run}"),
    };
    let org = format!("org_{tag}_{run}");
    let bot = format!("bot_{tag}_{run}");
    let task = format!("task_{tag}_{run}");
    let attempt = format!("attempt_{tag}_{run}");
    sqlx::query(r#"INSERT INTO "organization" (id, slug, name, "createdAt") VALUES ($1, $1, $1, now())"#)
        .bind(&org).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO "user" (id, email, name, "createdAt", "updatedAt") VALUES ($1, $2, $1, now(), now())"#)
        .bind(&fx.user).bind(format!("{}@example.test", fx.user)).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO spaces (id, "organizationId", name) VALUES ($1, $2, 'S')"#)
        .bind(&fx.space).bind(&org).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO "member" (id, "organizationId", "userId", role, "createdAt") VALUES ($1, $2, $3, 'owner', now())"#)
        .bind(format!("member_{}", fx.user)).bind(&org).bind(&fx.user).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", "createdAt") VALUES ($1, $2, $3, $4, now())"#)
        .bind(format!("sm_{}", fx.user)).bind(&fx.space).bind(&org).bind(&fx.user).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "createdAt", "updatedAt") VALUES ($1, $2, $3, 'B', 'blue', 'shared', now(), now())"#)
        .bind(&bot).bind(&fx.space).bind(&fx.user).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO threads (id, "spaceId", "userId", "botId", "createdAt") VALUES ($1, $2, $3, $4, now())"#)
        .bind(&fx.thread).bind(&fx.space).bind(&fx.user).bind(&bot).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "createdAt", "updatedAt") VALUES ($1, $2, $3, $4, $5, 'work', 'running', now(), now())"#)
        .bind(&task).bind(&fx.space).bind(&bot).bind(&fx.thread).bind(&fx.user).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId", status, trigger, "leaseOwner", "leaseFence", "createdAt", "updatedAt") VALUES ($1, $2, $3, $4, $5, $6, 'running', 'user', 'worker-test', 7, now(), now())"#)
        .bind(&fx.run_id).bind(&fx.space).bind(&bot).bind(&fx.thread).bind(&task).bind(&fx.user)
        .execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO attempts (id, "runId", fence, status, "startedAt") VALUES ($1, $2, 7, 'running', now())"#)
        .bind(&attempt).bind(&fx.run_id).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO rakazo_runs (run_id, bot_id, thread_id, prompt, status, status_history, task_id, space_id, user_id, created_at, updated_at, trigger) VALUES ($1, $2, $3, 'work', 'running', '["running"]'::jsonb, $4, $5, $6, now(), now(), 'user')"#)
        .bind(&fx.run_id).bind(&bot).bind(&fx.thread).bind(&task).bind(&fx.space).bind(&fx.user)
        .execute(pool).await.unwrap();
    fx
}

/// Insert the intended effect and pause the run onto
/// an approval card carrying `extra` block fields.

/// Insert the intended effect and pause the run onto
/// an approval card carrying `extra` block fields.
async fn seed_approval(
    pool: &PgPool,
    fx: &Fx,
    tag: &str,
    kind: &str,
    request: Value,
    batch_actions: Option<Value>,
    extra: Value,
) -> String {
    let effect_id = format!("effect_{tag}_{}", nonce());
    sqlx::query(
        r#"INSERT INTO external_effects
             (id, "spaceId", "runId", kind, "idempotencyKey", status, request, "batchActions", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, 'intended', $6, $7, now())"#,
    )
    .bind(&effect_id)
    .bind(&fx.space)
    .bind(&fx.run_id)
    .bind(kind)
    .bind(format!("{effect_id}-key"))
    .bind(&request)
    .bind(batch_actions)
    .execute(pool)
    .await
    .unwrap();
    let mut block = json!({
        "kind": "ask",
        "text": format!("Approve the {kind} call?"),
        "approvalEffectId": effect_id,
        "actions": [
            {"id": "allow", "label": "Allow once"},
            {"id": "always", "label": "Always allow"},
            {"id": "deny", "label": "Deny"},
        ],
    });
    if let (Some(block), Some(extra)) = (block.as_object_mut(), extra.as_object()) {
        for (key, value) in extra {
            block.insert(key.clone(), value.clone());
        }
    }
    pause_card(pool, fx, block).await;
    effect_id
}

async fn pause_card(pool: &PgPool, fx: &Fx, block: Value) {
    let bot: String = sqlx::query_scalar(r#"SELECT "botId" FROM runs WHERE id = $1"#)
        .bind(&fx.run_id)
        .fetch_one(pool)
        .await
        .unwrap();
    let attempt: String = sqlx::query_scalar("SELECT id FROM attempts WHERE \"runId\" = $1")
        .bind(&fx.run_id)
        .fetch_one(pool)
        .await
        .unwrap();
    let mut tx = pool.begin().await.unwrap();
    pause_run_in(
        &mut tx,
        None,
        PauseInput {
            space_id: &fx.space,
            thread_id: &fx.thread,
            bot_id: &bot,
            run_id: &fx.run_id,
            attempt_id: Some(&attempt),
            lease: RunLeaseRef {
                owner: "worker-test",
                fence: 7,
            },
            blocks: vec![block],
            offered_actions: Some(vec![
                ("allow".to_owned(), "Allow once".to_owned()),
                ("always".to_owned(), "Always allow".to_owned()),
                ("deny".to_owned(), "Deny".to_owned()),
            ]),
            request_thread_id: None,
        },
        None,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
}



async fn effect_state(pool: &PgPool, effect_id: &str) -> (String, Option<Value>) {
    let row = sqlx::query(
        r#"SELECT status, result FROM external_effects WHERE id = $1"#,
    )
    .bind(effect_id)
    .fetch_one(pool)
    .await
    .unwrap();
    (row.get("status"), row.get("result"))
}

async fn run_status(pool: &PgPool, fx: &Fx) -> String {
    sqlx::query_scalar("SELECT status FROM runs WHERE id = $1")
        .bind(&fx.run_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_expire_open_card_denies_expired() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "expopen").await;
        let effect = seed_approval(
            &pool,
            &fx,
            "expopen",
            "send_email",
            json!({"to": "a@example.test"}),
            None,
            json!({}),
        )
        .await;
        let answered = expire_approval_card(&pool, None, &fx.run_id, &effect)
            .await
            .unwrap();
        assert!(answered);
        let (status, result) = effect_state(&pool, &effect).await;
        assert_eq!(status, "denied");
        let result = result.expect("expired result stored");
        assert_eq!(result["expired"], true);
        assert_eq!(run_status(&pool, &fx).await, "queued");
        // A second expiry finds nothing open.
        let again = expire_approval_card(&pool, None, &fx.run_id, &effect)
            .await
            .unwrap();
        assert!(!again);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_expire_wrong_effect_and_missing_run_noop() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "expwrong").await;
        let effect = seed_approval(
            &pool,
            &fx,
            "expwrong",
            "send_email",
            json!({"to": "a@example.test"}),
            None,
            json!({}),
        )
        .await;
        assert!(!expire_approval_card(&pool, None, &fx.run_id, "eff_nope")
            .await
            .unwrap());
        assert!(!expire_approval_card(&pool, None, "run_nope", &effect)
            .await
            .unwrap());
        let (status, result) = effect_state(&pool, &effect).await;
        assert_eq!(status, "intended");
        assert!(result.is_none());
        assert_eq!(run_status(&pool, &fx).await, "waiting_input");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_expire_handler_answers_and_wakes() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "exphandler").await;
        let effect = seed_approval(
            &pool,
            &fx,
            "exphandler",
            "send_email",
            json!({"to": "a@example.test"}),
            None,
            json!({}),
        )
        .await;
        let handler = approval_expire_handler_pg(pool.clone(), None);
        let ctx = JobContext {
            worker_id: "test-worker".to_owned(),
            stopping: AbortSignal::new(),
            drain: AbortSignal::new(),
            queue: Arc::new(WorkerQueue::memory()),
        };
        let job = rakazo_db::ClaimedJob {
            id: 7,
            name: "approval.expire".to_owned(),
            payload: json!({"runId": fx.run_id, "effectId": effect}),
            queue_name: None,
            attempts: 1,
            max_attempts: 25,
            replace_key: Some(format!("approval.expire:{effect}")),
            locked_by: "test-worker".to_owned(),
        };
        let outcome = handler(ctx, job).await.unwrap();
        assert!(matches!(outcome, HandlerOutcome::Ack));
        let (status, _) = effect_state(&pool, &effect).await;
        assert_eq!(status, "denied");
        let wake_key = format!("run:{}", fx.run_id);
        let queued: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM rakazo_jobs WHERE key = $1 AND task = 'run.continue'"#,
        )
        .bind(&wake_key)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(queued, 1, "run.continue wake enqueued");
    })
    .await;
}

