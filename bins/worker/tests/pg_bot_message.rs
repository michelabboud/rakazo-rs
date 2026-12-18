//! H8 gated PG proof: a scripted run completing through the real
//! worker handler persists the bot's message + creation event in the
//! fenced completion transaction (members marked unread, seqs
//! allocated), and a second completion continues the sequence.
//! A stale fence persists nothing.

use std::sync::Arc;

use rakazo_adapters::ScriptedTurn;
use rakazo_contracts::ids::RunStatus;
use rakazo_db::PgJobQueue;
use rakazo_worker::dispatch::{HandlerOutcome, JobContext, run_continue_handler};
use rakazo_worker::queue::WorkerQueue;
use rakazo_worker::run_store::{RunRecord, RunStore};
use rakazo_worker::runtime::WorkerRuntime;
use rakazo_worker::telemetry::NoopSpanExporter;
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;

async fn seed_thread(pool: &PgPool, run_tag: &str) -> (String, String, String, String) {
    let space = format!("space_bm_{run_tag}");
    let user = format!("user_bm_{run_tag}");
    let bot = format!("bot_bm_{run_tag}");
    let thread = format!("thread_bm_{run_tag}");
    sqlx::query(r#"INSERT INTO "organization" (id, slug, name, "createdAt") VALUES ($1, $1, 'BM', now()) ON CONFLICT (id) DO NOTHING"#)
        .bind(format!("org_bm_{run_tag}"))
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(r#"INSERT INTO spaces (id, "organizationId", name) VALUES ($1, $2, 'BM') ON CONFLICT (id) DO NOTHING"#)
        .bind(&space)
        .bind(format!("org_bm_{run_tag}"))
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(r#"INSERT INTO "user" ("id", "name", "email", "updatedAt") VALUES ($1, 'BM', $2, now()) ON CONFLICT (id) DO NOTHING"#)
        .bind(&user)
        .bind(format!("{user}@example.test"))
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(r#"INSERT INTO "member" (id, "organizationId", "userId", role, "createdAt") VALUES ($1, $2, $3, 'owner', now()) ON CONFLICT (id) DO NOTHING"#)
        .bind(format!("member_bm_{run_tag}"))
        .bind(format!("org_bm_{run_tag}"))
        .bind(&user)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(r#"INSERT INTO space_members ("id", "spaceId", "organizationId", "userId", "createdAt") VALUES ($1, $2, $3, $4, now()) ON CONFLICT ("id") DO NOTHING"#)
        .bind(format!("member_bm_{run_tag}"))
        .bind(&space)
        .bind(format!("org_bm_{run_tag}"))
        .bind(&user)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(r#"INSERT INTO bots ("id", "spaceId", "userId", "name", "color", "updatedAt") VALUES ($1, $2, $3, 'BM', 'blue', now()) ON CONFLICT (id) DO NOTHING"#)
        .bind(&bot)
        .bind(&space)
        .bind(&user)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(r#"INSERT INTO threads ("id", "spaceId", "botId", "userId") VALUES ($1, $2, $3, $4) ON CONFLICT (id) DO NOTHING"#)
        .bind(&thread)
        .bind(&space)
        .bind(&bot)
        .bind(&user)
        .execute(pool)
        .await
        .unwrap();
    (space, user, bot, thread)
}

fn record(run_id: &str, bot: &str, thread: &str, text: &str) -> RunRecord {
    RunRecord {
        run_id: run_id.to_owned(),
        bot_id: bot.to_owned(),
        thread_id: thread.to_owned(),
        prompt: "hi bot".to_owned(),
        model_provider: None,
        model_id: None,
        script: Some(vec![ScriptedTurn {
            assistant: Some(text.to_owned()),
            complete: true,
            ..Default::default()
        }]),
        status: RunStatus::Queued,
        status_history: vec![RunStatus::Queued],
        fence: 0,
        events: Vec::new(),
        checkpoint: None,
    }
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_worker_completion_persists_bot_message_and_event() {
    let url = std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test");
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect(&url)
        .await
        .expect("connect TEST_DATABASE_URL");
    rakazo_db::migrate::migrate_all(&pool)
        .await
        .expect("apply exported base schema");
    rakazo_worker::run_store::ensure_run_schema(&pool)
        .await
        .expect("rakazo_runs schema");
    PgJobQueue::new(pool.clone()).migrate().await.unwrap();

    let run_tag = format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let (_space, user, bot, thread) = seed_thread(&pool, &run_tag).await;

    let store = Arc::new(RunStore::pg(pool.clone()));
    store
        .create(record(&format!("run_bm1_{run_tag}"), &bot, &thread, "hello from the bot"))
        .await
        .unwrap();
    store
        .create(record(&format!("run_bm2_{run_tag}"), &bot, &thread, "second reply"))
        .await
        .unwrap();

    let queue = Arc::new(WorkerQueue::pg(PgJobQueue::new(pool.clone())));
    let handler = run_continue_handler(
        store.clone(),
        WorkerRuntime::scripted(),
        Arc::new(NoopSpanExporter),
    );
    let ctx = JobContext {
        worker_id: "test-worker".to_owned(),
        stopping: rakazo_adapters::AbortSignal::new(),
        drain: rakazo_adapters::AbortSignal::new(),
        queue: queue.clone(),
    };

    for (index, run_id) in ["run_bm1", "run_bm2"].iter().enumerate() {
        let job = rakazo_db::ClaimedJob {
            id: index as i64 + 1,
            name: "run.continue".to_owned(),
            payload: serde_json::json!({ "runId": format!("{run_id}_{run_tag}") }),
            queue_name: None,
            attempts: 1,
            max_attempts: 25,
            replace_key: None,
            locked_by: "test-worker".to_owned(),
        };
        let outcome = handler(ctx.clone(), job).await.unwrap();
        assert_eq!(outcome, HandlerOutcome::Ack, "run {run_id} completes clean");
    }

    // Two bot messages, seqs 0 and 1, run-linked, text intact.
    let messages: Vec<(i32, String, String)> = sqlx::query_as(
        r#"SELECT "seq", "blocks"::text, "runId" FROM "messages"
           WHERE "threadId" = $1 AND "role" = 'bot' ORDER BY "seq""#,
    )
    .bind(&thread)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].0, 0);
    assert!(messages[0].1.contains("hello from the bot"), "{}", messages[0].1);
    assert_eq!(messages[1].0, 1);
    assert!(messages[1].1.contains("second reply"));

    // Creation events persisted beside them.
    let events: i64 = sqlx::query_scalar(
        r#"SELECT COUNT(*) FROM "events" WHERE "threadId" = $1 AND "type" = 'thread.message.created'"#,
    )
    .bind(&thread)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(events, 2);

    // Members marked unread by the bot's messages.
    let unread: bool = sqlx::query_scalar(
        r#"SELECT "unread" FROM "thread_reads" WHERE "threadId" = $1 AND "userId" = $2"#,
    )
    .bind(&thread)
    .bind(&user)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(unread);

    // Runs settled completed with history.
    for run_id in [format!("run_bm1_{run_tag}"), format!("run_bm2_{run_tag}")] {
        let record = store.get(&run_id).await.unwrap().expect("run exists");
        assert_eq!(record.status, RunStatus::Completed, "{run_id}");
        assert!(record.status_history.contains(&RunStatus::Completed));
    }

    // Stale fence: a replaced lease's completion persists nothing.
    // (Handler-level races load the current fence at claim time, so
    // the mid-turn replacement is exercised at the persistence layer
    // with the pre-bump expected fence.)
    let stale_run = format!("run_bm3_{run_tag}");
    store
        .create(record(&stale_run, &bot, &thread, "must not persist"))
        .await
        .unwrap();
    sqlx::query("UPDATE public.rakazo_runs SET fence = fence + 1 WHERE run_id = $1")
        .bind(&stale_run)
        .execute(&pool)
        .await
        .unwrap();
    let settled = rakazo_worker::bot_message::persist_bot_completion(
        &pool,
        None,
        &stale_run,
        &bot,
        &thread,
        0,
        "must not persist",
        None,
    )
    .await
    .unwrap();
    assert!(!settled, "stale fence must not settle");
    let persisted: i64 = sqlx::query_scalar(
        r#"SELECT COUNT(*) FROM "messages" WHERE "threadId" = $1 AND "blocks"::text LIKE '%must not persist%'"#,
    )
    .bind(&thread)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(persisted, 0);
    let _ = ctx;
}
