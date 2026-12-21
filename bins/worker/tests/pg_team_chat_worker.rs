//! MSG-14 acceptance: the team-chat engage backup job
//! and stalled sweep over PG.

use std::sync::Arc;

use chrono::Utc;
use rakazo_adapters::AbortSignal;
use rakazo_db::queue::PgJobQueue;
use rakazo_db::team_chat::{NewTeamMessage, TeamChatRepository};
use rakazo_worker::dispatch::{HandlerOutcome, JobContext};
use rakazo_worker::queue::WorkerQueue;
use rakazo_worker::team_chat::{engage_handler, sweep_pass};
use serde_json::json;
use sqlx::{PgPool, postgres::PgPoolOptions};

async fn connect() -> PgPool {
    let url = std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test");
    let pool = PgPoolOptions::new()
        .max_connections(6)
        .connect(&url)
        .await
        .expect("connect TEST_DATABASE_URL");
    rakazo_db::migrate::migrate_all(&pool)
        .await
        .expect("apply exported base schema");
    PgJobQueue::new(pool.clone())
        .migrate()
        .await
        .expect("jobs schema");
    pool
}

fn uniq(tag: &str) -> String {
    format!(
        "{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    )
}

struct Person {
    space: String,
    user: String,
    bot: String,
}

async fn person(pool: &PgPool, tag: &str) -> Person {
    let run = uniq(tag);
    let space = format!("space_{run}");
    let user = format!("user_{run}");
    let bot = format!("bot_{run}");
    sqlx::query(
        r#"INSERT INTO organization (id, slug, name, "createdAt") VALUES ($1,$1,'Org',now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&space)
    .execute(pool)
    .await
    .expect("org");
    sqlx::query(
        r#"INSERT INTO spaces (id, "organizationId", name) VALUES ($1,$2,'Space')
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&space)
    .bind(&space)
    .execute(pool)
    .await
    .expect("space");
    sqlx::query(
        r#"INSERT INTO "user" (id, name, email, "updatedAt") VALUES ($1,'Ann',$2,now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&user)
    .bind(format!("{user}@example.invalid"))
    .execute(pool)
    .await
    .expect("user");
    sqlx::query(
        r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "updatedAt")
           VALUES ($1,$2,$3,'Bot','blue','shared',now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&bot)
    .bind(&space)
    .bind(&user)
    .execute(pool)
    .await
    .expect("bot");
    sqlx::query(
        r#"INSERT INTO threads (id, "spaceId", "botId", "userId", "nextMessageSeq")
           VALUES ($1,$2,$3,$4,2) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(format!("thread_{run}"))
    .bind(&space)
    .bind(&bot)
    .bind(&user)
    .execute(pool)
    .await
    .expect("bot thread");
    let member = uniq("mem");
    sqlx::query(
        r#"INSERT INTO member (id, "organizationId", "userId", role, "createdAt")
           VALUES ($1,$2,$3,'member',now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&member)
    .bind(&space)
    .bind(&user)
    .execute(pool)
    .await
    .expect("member");
    sqlx::query(
        r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", role, "createdAt")
           VALUES ($1,$2,$2,$3,'member',now())
           ON CONFLICT ("spaceId", "userId") DO NOTHING"#,
    )
    .bind(format!("sm_{member}"))
    .bind(&space)
    .bind(&user)
    .execute(pool)
    .await
    .expect("space member");
    Person { space, user, bot }
}

/// Records one message on a fresh conversation (the
/// bridge's writes, as another process left them).
async fn record(
    pool: &PgPool,
    p: &Person,
    event_id: &str,
    kind: &str,
    status: &str,
    conversation_id: &str,
) -> String {
    let repo = TeamChatRepository::new(pool.clone());
    let workspace = format!("T1-{}", uniq("ws"));
    let conversation = repo
        .upsert_conversation(&rakazo_db::team_chat::UpsertConversation {
            provider: "slack",
            workspace_id: &workspace,
            conversation_key: "C1",
            conversation_id,
            display_name: Some("general"),
            participant_names: &[],
            space_id: p.space.clone(),
            user_id: p.user.clone(),
            bot_id: p.bot.clone(),
        })
        .await
        .expect("conversation");
    let row = repo
        .record(
            &conversation.id,
            &NewTeamMessage {
                event_id,
                kind,
                sender_id: "U1",
                sender_name: "Ann",
                sender_is_bot: false,
                content: "@bot hello",
                reply_thread_id: None,
            },
            status,
        )
        .await
        .expect("record");
    row.id
}

fn ctx() -> JobContext {
    JobContext {
        worker_id: "test-worker".to_owned(),
        stopping: AbortSignal::new(),
        drain: AbortSignal::new(),
        queue: Arc::new(WorkerQueue::memory()),
    }
}

async fn run_engage(pool: &PgPool, external_id: &str) {
    let handler = engage_handler(pool.clone(), None);
    let job = rakazo_db::ClaimedJob {
        id: 7,
        name: "team_chat.engage".to_owned(),
        payload: json!({ "externalMessageId": external_id }),
        queue_name: None,
        attempts: 1,
        max_attempts: 25,
        replace_key: Some(format!("team_chat.engage:{external_id}")),
        locked_by: "test-worker".to_owned(),
    };
    let outcome = handler(ctx(), job).await.expect("engage runs");
    assert!(matches!(outcome, HandlerOutcome::Ack));
}

async fn status_of(pool: &PgPool, external_id: &str) -> String {
    sqlx::query_scalar(r#"SELECT status FROM external_messages WHERE id = $1"#)
        .bind(external_id)
        .fetch_one(pool)
        .await
        .expect("status")
}

async fn runs_for(pool: &PgPool, bot: &str) -> i64 {
    sqlx::query_scalar(
        r#"SELECT count(*) FROM runs r JOIN tasks t ON t.id = r."taskId"
           WHERE r."botId" = $1 AND r.trigger = 'messaging'"#,
    )
    .bind(bot)
    .fetch_one(pool)
    .await
    .expect("runs")
}

async fn job_exists(pool: &PgPool, key: &str) -> bool {
    sqlx::query_scalar::<_, bool>(
        r#"SELECT EXISTS (SELECT 1 FROM public.rakazo_jobs WHERE key = $1)"#,
    )
    .bind(key)
    .fetch_one(pool)
    .await
    .expect("job exists")
}

async fn cleanup(pool: &PgPool, p: &Person) {
    let queries = [
        r#"DELETE FROM public.rakazo_jobs WHERE key IN (SELECT 'run:' || id FROM runs WHERE "spaceId" = $1)"#,
        r#"DELETE FROM public.rakazo_jobs WHERE key LIKE 'team_chat.%'"#,
        r#"DELETE FROM public.rakazo_jobs WHERE key LIKE 'messaging.reply:%'"#,
        r#"DELETE FROM rakazo_runs WHERE run_id IN (SELECT id FROM runs WHERE "spaceId" = $1)"#,
        r#"DELETE FROM runs WHERE "spaceId" = $1"#,
        r#"DELETE FROM tasks WHERE "spaceId" = $1"#,
        r#"DELETE FROM messages WHERE "threadId" IN (SELECT id FROM threads WHERE "spaceId" = $1)"#,
        r#"DELETE FROM external_messages WHERE "externalConversationId" IN (SELECT id FROM external_conversations WHERE "spaceId" = $1)"#,
        r#"DELETE FROM threads WHERE "spaceId" = $1"#,
        r#"DELETE FROM external_conversations WHERE "spaceId" = $1"#,
        r#"DELETE FROM bots WHERE "spaceId" = $1"#,
        r#"DELETE FROM space_members WHERE "spaceId" = $1"#,
        r#"DELETE FROM spaces WHERE id = $1"#,
        r#"DELETE FROM "user" WHERE id = $1"#,
        r#"DELETE FROM organization WHERE id = $1"#,
    ];
    for (index, query) in queries.iter().enumerate() {
        let _ = if index == queries.len() - 2 {
            sqlx::query(*query).bind(&p.user).execute(pool).await
        } else {
            sqlx::query(*query).bind(&p.space).execute(pool).await
        };
    }
}

/// A received message the receiver never answered: the
/// backup job starts its run.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn engage_answers_a_received_message() {
    let pool = connect().await;
    let p = person(&pool, "tw1").await;
    let id = record(&pool, &p, "1700.2", "mention", "received", "slack:C1").await;
    run_engage(&pool, &id).await;
    assert_eq!(status_of(&pool, &id).await, "running");
    assert_eq!(runs_for(&pool, &p.bot).await, 1);
    cleanup(&pool, &p).await;
}

/// A deferred mention: routing ran out of time, the
/// backup job answers it.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn engage_answers_a_deferred_mention() {
    let pool = connect().await;
    let p = person(&pool, "tw2").await;
    let id = record(&pool, &p, "1700.2", "mention", "deferred", "slack:C1").await;
    run_engage(&pool, &id).await;
    assert_eq!(status_of(&pool, &id).await, "running");
    assert_eq!(runs_for(&pool, &p.bot).await, 1);
    cleanup(&pool, &p).await;
}

/// A deferred ambient message parks as observed with
/// its decision scheduled, never answered directly.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn engage_parks_a_deferred_ambient() {
    let pool = connect().await;
    let p = person(&pool, "tw3").await;
    let id = record(&pool, &p, "1700.2", "ambient", "deferred", "slack:C1").await;
    run_engage(&pool, &id).await;
    assert_eq!(status_of(&pool, &id).await, "observed");
    assert_eq!(runs_for(&pool, &p.bot).await, 0);
    let conversation_id: String = sqlx::query_scalar(
        r#"SELECT "externalConversationId" FROM external_messages WHERE id = $1"#,
    )
    .bind(&id)
    .fetch_one(&pool)
    .await
    .expect("conv");
    assert!(
        job_exists(&pool, &format!("team_chat.ambient:{conversation_id}")).await,
        "ambient decision scheduled"
    );
    cleanup(&pool, &p).await;
}

/// A message whose workspace removed the bot is
/// dropped, not answered.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn engage_drops_when_unavailable() {
    let pool = connect().await;
    let p = person(&pool, "tw4").await;
    let gone = format!("installation_{}", uniq("gone"));
    let id = record(
        &pool,
        &p,
        "1700.2",
        "mention",
        "received",
        &format!("slack~{gone}:C1"),
    )
    .await;
    run_engage(&pool, &id).await;
    assert_eq!(status_of(&pool, &id).await, "ignored");
    assert_eq!(runs_for(&pool, &p.bot).await, 0);
    cleanup(&pool, &p).await;
}

/// The sweep gives a stalled received message its job
/// back and a finished run its reply job.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn sweep_recovers_stalled_messages() {
    let pool = connect().await;
    let p = person(&pool, "tw5").await;
    let waiting = record(&pool, &p, "1700.2", "mention", "received", "slack:C1").await;
    let answered = record(&pool, &p, "1700.3", "mention", "received", "slack:C2").await;
    // Cut the waiting message's job and age both rows.
    sqlx::query("DELETE FROM public.rakazo_jobs WHERE key = $1")
        .bind(format!("team_chat.engage:{waiting}"))
        .execute(&pool)
        .await
        .expect("cut job");
    // The second message's run finished without recording.
    let repo = TeamChatRepository::new(pool.clone());
    repo.start_agent_run(&answered, &["received"])
        .await
        .expect("start run");
    let run_id: String =
        sqlx::query_scalar(r#"SELECT "runId" FROM external_messages WHERE id = $1"#)
            .bind(&answered)
            .fetch_one(&pool)
            .await
            .expect("run id");
    sqlx::query("UPDATE runs SET status = 'completed' WHERE id = $1")
        .bind(&run_id)
        .execute(&pool)
        .await
        .expect("finish run");
    sqlx::query(
        r#"UPDATE external_messages SET "updatedAt" = now() - interval '10 minutes'
           WHERE id = ANY($1::text[])"#,
    )
    .bind(&[waiting.clone(), answered.clone()])
    .execute(&pool)
    .await
    .expect("age rows");
    let queue = PgJobQueue::new(pool.clone());
    let cursor = std::sync::Mutex::new(None);
    sweep_pass(&repo, &queue, &cursor, Utc::now())
        .await
        .expect("sweep");
    assert!(
        job_exists(&pool, &format!("team_chat.engage:{waiting}")).await,
        "waiting message got its job back"
    );
    assert!(
        job_exists(&pool, &format!("messaging.reply:{run_id}")).await,
        "finished run got its reply job"
    );
    cleanup(&pool, &p).await;
}
