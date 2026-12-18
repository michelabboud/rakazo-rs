//! PAG-17 acceptance: the `media.poll` job posts a finished video
//! once (file, charge, message, follow-up turn) even after its run
//! ended; a gone recipient closes silently; a failed or lost
//! source fails with a turn; a hosted service without video waits
//! untouched; a paused space holds without an attempt; recovery
//! re-queues stalled jobs and leaves planned ones alone.
//! Gated like the other worker PG suites.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use rakazo_adapters::media::{
    Capabilities, MediaError, MediaProvider, MediaSignal, Output, Prices, SourceImage, VideoJob,
};
use rakazo_adapters::AbortSignal;
use rakazo_db::artifact_files::ArtifactFiles;
use rakazo_db::media_jobs::MediaJobs;
use rakazo_db::run_artifacts::FileDeps;
use rakazo_db::PgJobQueue;
use rakazo_worker::dispatch::{HandlerOutcome, JobContext};
use rakazo_worker::media::poll::{media_poll_handler, poll_media_video, reconcile_media_videos};
use rakazo_worker::media::MediaDeps;
use rakazo_worker::queue::WorkerQueue;
use serde_json::json;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{AssertSqlSafe, PgPool};

fn test_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test")
}

async fn with_database<F, Fut>(exercise: F)
where
    F: FnOnce(PgPool, PathBuf) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let options: PgConnectOptions = test_url().parse().expect("parse TEST_DATABASE_URL");
    let admin = PgPoolOptions::new()
        .connect_with(options.clone())
        .await
        .unwrap();
    let dbname: String =
        sqlx::query_scalar("SELECT 'media_poll_' || replace(gen_random_uuid()::text, '-', '')")
            .fetch_one(&admin)
            .await
            .unwrap();
    sqlx::query(AssertSqlSafe(format!("CREATE DATABASE \"{dbname}\"")))
        .execute(&admin)
        .await
        .unwrap();
    let pool = PgPoolOptions::new().max_connections(8).connect_lazy_with(
        options.database(&dbname).options([("TimeZone", "UTC")]),
    );
    let root = std::env::temp_dir().join(format!(
        "rakazo-pag17-{}-{}",
        std::process::id(),
        dbname.strip_prefix("media_poll_").unwrap_or("x")
    ));
    let check = tokio::spawn({
        let pool = pool.clone();
        let root = root.clone();
        async move {
            rakazo_db::migrate_all(&pool).await.unwrap();
            rakazo_db::public_tasks::ensure_run_schema(&pool).await.unwrap();
            PgJobQueue::new(pool.clone()).migrate().await.unwrap();
            exercise(pool, root).await;
        }
    })
    .await;
    pool.close().await;
    sqlx::query(
        "SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
         WHERE datname = $1 AND pid <> pg_backend_pid()",
    )
    .bind(&dbname)
    .execute(&admin)
    .await
    .unwrap();
    sqlx::query(AssertSqlSafe(format!("DROP DATABASE \"{dbname}\"")))
        .execute(&admin)
        .await
        .unwrap();
    let _ = tokio::fs::remove_dir_all(&root).await;
    check.unwrap();
}

#[derive(Clone, Copy)]
enum PollStub {
    Completed,
    Failed,
    Running,
}

struct StubProvider {
    video: bool,
    poll: PollStub,
}

#[async_trait]
impl MediaProvider for StubProvider {
    fn id(&self) -> &'static str {
        "stub"
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            images: true,
            video: self.video,
            offline: false,
            image_edits: false,
        }
    }

    fn prices(&self) -> Prices {
        Prices {
            image_micros: 0,
            video_micros: 0,
        }
    }

    fn prices_listed(&self) -> Option<rakazo_adapters::media::ListedPrices> {
        None
    }

    async fn image(
        &self,
        _prompt: &str,
        _images: &[SourceImage],
        _signal: &MediaSignal,
    ) -> Result<Output, MediaError> {
        Err(MediaError::provider_failure())
    }

    async fn start_video(
        &self,
        _prompt: &str,
        _signal: &MediaSignal,
    ) -> Result<VideoJob, MediaError> {
        Ok(VideoJob::Queued {
            id: "srv-1".to_owned(),
            progress: None,
        })
    }

    async fn poll_video(
        &self,
        id: &str,
        signal: &MediaSignal,
    ) -> Result<VideoJob, MediaError> {
        signal.check()?;
        Ok(match self.poll {
            PollStub::Completed => VideoJob::Completed {
                id: id.to_owned(),
                output: Output {
                    bytes: b"stub-mp4-bytes".to_vec(),
                    mime: "video/mp4",
                    cost_micros: None,
                },
            },
            PollStub::Failed => VideoJob::Failed { id: id.to_owned() },
            PollStub::Running => VideoJob::Running {
                id: id.to_owned(),
                progress: Some(0.5),
            },
        })
    }
}

#[allow(dead_code)]
struct Fx {
    space: String,
    org: String,
    user: String,
    bot: String,
    thread: String,
    run: String,
    job: String,
}

async fn seed(pool: &PgPool, tag: &str, source: serde_json::Value, generation: i64) -> Fx {
    let org = format!("org_{tag}");
    let space = format!("space_{tag}");
    let user = format!("user_{tag}");
    let bot = format!("bot_{tag}");
    let thread = format!("thread_{tag}");
    let task = format!("task_{tag}");
    let run = format!("run_{tag}");
    let job = format!("job_{tag}");
    sqlx::query(r#"INSERT INTO "organization" (id, slug, name, "createdAt") VALUES ($1,$1,'T',now())"#)
        .bind(&org).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO spaces (id, "organizationId", name) VALUES ($1,$2,'T')"#)
        .bind(&space).bind(&org).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO "user" ("id","name","email","updatedAt") VALUES ($1,'T',$2,now())"#)
        .bind(&user).bind(format!("{user}@example.test")).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO "member" (id,"organizationId","userId",role,"createdAt") VALUES ($1,$2,$3,'owner',now())"#)
        .bind(format!("member_{user}")).bind(&org).bind(&user).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO space_members ("id","spaceId","organizationId","userId","createdAt") VALUES ($1,$2,$3,$4,now())"#)
        .bind(format!("sm_{user}")).bind(&space).bind(&org).bind(&user).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO bots ("id","spaceId","userId","name","color","conversationMode","updatedAt") VALUES ($1,$2,$3,'T','blue','shared',now())"#)
        .bind(&bot).bind(&space).bind(&user).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO threads ("id","spaceId","botId","userId","historyCompactionGeneration") VALUES ($1,$2,$3,$4,$5)"#)
        .bind(&thread).bind(&space).bind(&bot).bind(&user).bind(generation)
        .execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO tasks (id, "spaceId", "threadId", "botId", "userId", status, prompt, "updatedAt") VALUES ($1,$2,$3,$4,$5,'completed','p',now())"#)
        .bind(&task).bind(&space).bind(&thread).bind(&bot).bind(&user).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId", status, trigger, "updatedAt") VALUES ($1,$2,$3,$4,$5,$6,'completed','chat',now())"#)
        .bind(&run).bind(&space).bind(&bot).bind(&thread).bind(&task).bind(&user).execute(pool).await.unwrap();
    let request = json!({
        "tool": "generate_video",
        "prompt": "a cat",
        "executionId": "exec_1",
        "mediaSource": source,
        "threadGeneration": generation,
        "charge": { "organizationId": org, "micros": 5000 },
    });
    sqlx::query(
        r#"INSERT INTO external_effects
             (id, "spaceId", "runId", kind, "idempotencyKey", status, request, result, "createdAt", "updatedAt")
           VALUES ($1,$2,$3,'media_generation_job',$4,'media_pending',$5,$6,now(),now())"#,
    )
    .bind(&job)
    .bind(&space)
    .bind(&run)
    .bind(format!("media:{run}:0"))
    .bind(request)
    .bind(json!({ "provider": "stub", "jobId": "srv-1" }))
    .execute(pool)
    .await
    .unwrap();
    Fx { space, org, user, bot, thread, run, job }
}

fn deps(pool: &PgPool, root: &std::path::Path, hosted: Arc<dyn MediaProvider>) -> Arc<MediaDeps> {
    Arc::new(MediaDeps {
        pool: pool.clone(),
        jobs: MediaJobs::new(pool.clone()),
        queue: Arc::new(WorkerQueue::pg(PgJobQueue::new(pool.clone()))),
        files: FileDeps {
            pool: pool.clone(),
            files: ArtifactFiles::new(root.to_owned()),
            ring: None,
            max_upload_size_bytes: None,
        },
        ring: None,
        secret_key: None,
        hosted: Some(hosted),
        transport: Arc::new(rakazo_adapters::media::SafeMediaTransport::new()),
    })
}

fn stub(video: bool, poll: PollStub) -> Arc<dyn MediaProvider> {
    Arc::new(StubProvider { video, poll })
}

async fn job_status(pool: &PgPool, job: &str) -> String {
    sqlx::query_scalar("SELECT status FROM external_effects WHERE id = $1")
        .bind(job)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn count_where(pool: &PgPool, sql: &str, bind: &str) -> i64 {
    sqlx::query_scalar(AssertSqlSafe(sql.to_owned()))
        .bind(bind)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn finished_video_posts_once_with_charge_and_wake() {
    with_database(|pool, root| async move {
        let fx = seed(&pool, "done", json!({ "kind": "hosted" }), 3).await;
        let deps = deps(&pool, &root, stub(true, PollStub::Completed));

        poll_media_video(&deps, &fx.job).await.unwrap();
        // A second look at a settled job posts nothing again (Q2).
        poll_media_video(&deps, &fx.job).await.unwrap();

        assert_eq!(job_status(&pool, &fx.job).await, "media_completed");
        let result: serde_json::Value =
            sqlx::query_scalar("SELECT result FROM external_effects WHERE id = $1")
                .bind(&fx.job)
                .fetch_one(&pool)
                .await
                .unwrap();
        let artifact_id = result["artifactId"].as_str().expect("artifactId saved").to_owned();
        assert_eq!(result["provider"], "stub");

        let artifacts = count_where(
            &pool,
            "SELECT count(*) FROM artifacts WHERE \"spaceId\" = $1",
            &fx.space,
        )
        .await;
        assert_eq!(artifacts, 1, "one file");
        let charged: i64 = sqlx::query_scalar(
            "SELECT \"amountMicros\"::bigint FROM media_charges WHERE source = $1",
        )
        .bind(format!("media:{}", fx.job))
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(charged, 5000, "one charge at the saved price (no reported cost)");
        let messages = count_where(
            &pool,
            "SELECT count(*) FROM messages WHERE \"threadId\" = $1 AND role = 'bot'",
            &fx.thread,
        )
        .await;
        assert_eq!(messages, 1, "one posted message");

        // The follow-up turn (Q7): queued run, trigger media, nonce, prompt.
        let wake: (String, String, String) = sqlx::query_as(
            r#"SELECT r.id, r.status, t.prompt FROM runs r
               JOIN tasks t ON t.id = r."taskId"
               WHERE r."clientNonce" = $1"#,
        )
        .bind(format!("media-wake:{}", fx.job))
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(wake.1, "queued");
        assert_eq!(
            wake.2,
            format!("Video job {} finished and is attached to the chat.", fx.job)
        );
        let queued_for_wake = count_where(
            &pool,
            "SELECT count(*) FROM rakazo_jobs WHERE task = 'run.continue' AND payload ->> 'runId' = $1",
            &wake.0,
        )
        .await;
        assert_eq!(queued_for_wake, 1, "the wake run was enqueued after commit");
        let _ = artifact_id;
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn cleared_chat_closes_silently() {
    with_database(|pool, root| async move {
        let fx = seed(&pool, "gone", json!({ "kind": "hosted" }), 3).await;
        // The chat was cleared after the job was saved (generation 4).
        sqlx::query("UPDATE threads SET \"historyCompactionGeneration\" = 4 WHERE id = $1")
            .bind(&fx.thread)
            .execute(&pool)
            .await
            .unwrap();
        let deps = deps(&pool, &root, stub(true, PollStub::Completed));
        poll_media_video(&deps, &fx.job).await.unwrap();

        assert_eq!(job_status(&pool, &fx.job).await, "media_failed");
        let messages = count_where(
            &pool,
            "SELECT count(*) FROM messages WHERE \"threadId\" = $1",
            &fx.thread,
        )
        .await;
        assert_eq!(messages, 0);
        let wakes = count_where(
            &pool,
            "SELECT count(*) FROM runs WHERE \"clientNonce\" = $1",
            &format!("media-wake:{}", fx.job),
        )
        .await;
        assert_eq!(wakes, 0, "no follow-up turn when nobody is left to tell");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn archived_bot_closes_silently() {
    with_database(|pool, root| async move {
        let fx = seed(&pool, "arch", json!({ "kind": "hosted" }), 3).await;
        sqlx::query("UPDATE bots SET \"archivedAt\" = now() WHERE id = $1")
            .bind(&fx.bot)
            .execute(&pool)
            .await
            .unwrap();
        let deps = deps(&pool, &root, stub(true, PollStub::Completed));
        poll_media_video(&deps, &fx.job).await.unwrap();

        assert_eq!(job_status(&pool, &fx.job).await, "media_failed");
        let wakes = count_where(
            &pool,
            "SELECT count(*) FROM runs WHERE \"clientNonce\" = $1",
            &format!("media-wake:{}", fx.job),
        )
        .await;
        assert_eq!(wakes, 0);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn provider_failure_fails_with_turn() {
    with_database(|pool, root| async move {
        let fx = seed(&pool, "fail", json!({ "kind": "hosted" }), 3).await;
        let deps = deps(&pool, &root, stub(true, PollStub::Failed));
        poll_media_video(&deps, &fx.job).await.unwrap();

        assert_eq!(job_status(&pool, &fx.job).await, "media_failed");
        let prompt: String = sqlx::query_scalar(
            r#"SELECT t.prompt FROM runs r JOIN tasks t ON t.id = r."taskId"
               WHERE r."clientNonce" = $1"#,
        )
        .bind(format!("media-wake:{}", fx.job))
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            prompt,
            format!("Video job {} failed. Do not resubmit unless the user asks.", fx.job)
        );
        let artifacts = count_where(
            &pool,
            "SELECT count(*) FROM artifacts WHERE \"spaceId\" = $1",
            &fx.space,
        )
        .await;
        assert_eq!(artifacts, 0);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn gone_connection_fails_with_turn() {
    with_database(|pool, root| async move {
        let fx = seed(
            &pool,
            "lost",
            json!({ "kind": "connection", "connectionId": "cred_missing", "model": "m1" }),
            3,
        )
        .await;
        let deps = deps(&pool, &root, stub(true, PollStub::Completed));
        poll_media_video(&deps, &fx.job).await.unwrap();

        assert_eq!(job_status(&pool, &fx.job).await, "media_failed");
        let wakes = count_where(
            &pool,
            "SELECT count(*) FROM runs WHERE \"clientNonce\" = $1",
            &format!("media-wake:{}", fx.job),
        )
        .await;
        assert_eq!(wakes, 1);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn hosted_without_video_is_left_untouched() {
    with_database(|pool, root| async move {
        let fx = seed(&pool, "wait", json!({ "kind": "hosted" }), 3).await;
        let deps = deps(&pool, &root, stub(false, PollStub::Completed));
        poll_media_video(&deps, &fx.job).await.unwrap();

        assert_eq!(job_status(&pool, &fx.job).await, "media_pending");
        let polled: i64 =
            sqlx::query_scalar("SELECT count(*) FROM rakazo_jobs WHERE task = 'media.poll'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(polled, 0, "no new look is scheduled while hosted video is gone");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn paused_space_holds_the_job() {
    with_database(|pool, root| async move {
        let fx = seed(&pool, "pause", json!({ "kind": "hosted" }), 3).await;
        sqlx::query("UPDATE spaces SET \"pausedAt\" = now() WHERE id = $1")
            .bind(&fx.space)
            .execute(&pool)
            .await
            .unwrap();
        let deps = deps(&pool, &root, stub(true, PollStub::Completed));
        let handler = media_poll_handler(Arc::clone(&deps));
        let ctx = JobContext {
            worker_id: "w1".to_owned(),
            stopping: AbortSignal::new(),
            drain: AbortSignal::new(),
            queue: Arc::clone(&deps.queue),
        };
        let claimed = rakazo_db::ClaimedJob {
            id: 1,
            name: "media.poll".to_owned(),
            payload: json!({ "jobId": fx.job }),
            queue_name: None,
            attempts: 1,
            max_attempts: 25,
            replace_key: Some(format!("media.poll:{}", fx.job)),
            locked_by: "w1".to_owned(),
        };
        let outcome = handler(ctx, claimed).await.unwrap();
        assert!(
            matches!(outcome, HandlerOutcome::Hold { delay_secs: 600 }),
            "paused space waits held: {outcome:?}"
        );
        assert_eq!(job_status(&pool, &fx.job).await, "media_pending");
        let wakes = count_where(
            &pool,
            "SELECT count(*) FROM runs WHERE \"clientNonce\" = $1",
            &format!("media-wake:{}", fx.job),
        )
        .await;
        assert_eq!(wakes, 0);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn reconcile_requeues_stalled_and_keeps_planned() {
    with_database(|pool, root| async move {
        let fx = seed(&pool, "rec", json!({ "kind": "hosted" }), 3).await;
        // 105 more stalled jobs (created+untouched >10 min ago) to
        // cross the 100-job page, plus the seeded one is stalled below.
        sqlx::query(
            r#"INSERT INTO external_effects
                 (id, "spaceId", "runId", kind, "idempotencyKey", status, request, result, "createdAt", "updatedAt")
               SELECT 'job_rec_' || g, $1, $2, 'media_generation_job',
                      'media:' || $2 || ':' || (g + 1), 'media_pending',
                      '{"tool":"generate_video","prompt":"p","executionId":"e","mediaSource":{"kind":"hosted"},"threadGeneration":3}'::jsonb,
                      '{"provider":"stub","jobId":"srv-1"}'::jsonb,
                      now() - interval '30 minutes', now() - interval '11 minutes'
               FROM generate_series(1, 105) AS g"#,
        )
        .bind(&fx.space)
        .bind(&fx.run)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("UPDATE external_effects SET \"updatedAt\" = now() - interval '11 minutes' WHERE id = $1")
            .bind(&fx.job)
            .execute(&pool)
            .await
            .unwrap();
        // A planned poll for the seeded job, due in an hour.
        sqlx::query(
            r#"INSERT INTO rakazo_jobs (task, payload, run_at, max_attempts, key, attempts)
               VALUES ('media.poll', $1, now() + interval '1 hour', 25, $2, 3)"#,
        )
        .bind(json!({ "jobId": fx.job }))
        .bind(format!("media.poll:{}", fx.job))
        .execute(&pool)
        .await
        .unwrap();
        let planned_before: (i64, i32) = sqlx::query_as(
            "SELECT extract(epoch from run_at)::bigint, attempts FROM rakazo_jobs WHERE key = $1",
        )
        .bind(format!("media.poll:{}", fx.job))
        .fetch_one(&pool)
        .await
        .unwrap();

        let deps = deps(&pool, &root, stub(true, PollStub::Running));
        reconcile_media_videos(&deps).await;

        let planned_after: (i64, i32) = sqlx::query_as(
            "SELECT extract(epoch from run_at)::bigint, attempts FROM rakazo_jobs WHERE key = $1",
        )
        .bind(format!("media.poll:{}", fx.job))
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(planned_before, planned_after, "a planned poll stays as scheduled");
        let queued: i64 = sqlx::query_scalar("SELECT count(*) FROM rakazo_jobs WHERE task = 'media.poll'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(queued, 106, "every stalled job recovered across pages");
    })
    .await;
}
