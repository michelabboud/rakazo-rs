//! PAG-16 acceptance through the tool executor: offer gating
//! (O1/O4), image completion and replay (J5), the per-run limit
//! (J7), video start behind `media.poll` (J13), unknown job
//! (J4), attached-picture edits with the declined recipient
//! (J1/J2/ACC-7), and the recovery hook reading a saved job (U1).

use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use rakazo_adapters::ai_recipient::ai_recipient;
use rakazo_adapters::media::{
    Capabilities, ListedPrices, MediaError, MediaProvider, MediaSignal, Output, Prices,
    SourceImage, VideoJob,
};
use rakazo_adapters::types::AbortSignal;
use rakazo_db::PgJobQueue;
use rakazo_contracts::account::AI_DISCLOSURE_VERSION;
use rakazo_page_kit::client::FakeOutcome;
use rakazo_page_kit::FakeRender;
use rakazo_worker::run_tools::context::{
    RunLease, RunScope, RunSource, RunToolContext, RunToolScope, ToolDeps,
};
use rakazo_adapters::types::BoxFuture;
use rakazo_db::external_effects::EffectRow;
use rakazo_worker::run_tools::execute::{CallGate, Decision, RunToolExecutor};
use rakazo_worker::run_tools::registry::ToolSpec;
use rakazo_worker::run_tools::reply::PreparedCall;
use rakazo_worker::run_tools::media;
use rakazo_worker::run_tools::occurrence::Occurrences;
use rakazo_worker::run_tools::registry::{Registry, ToolRegistrar};
use rakazo_worker::run_tools::reply::ToolCall;
use serde_json::{Value, json};
use sqlx::PgPool;

#[path = "../../api/src/pg_test_schema.rs"]
mod pg_test_schema;

fn test_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test")
}

#[derive(Default)]
struct StubState {
    image_calls: AtomicUsize,
    image_inputs: std::sync::Mutex<Vec<usize>>,
    video_starts: AtomicUsize,
}

/// A gate that runs every call without a person (the
/// production PersonGate judges approval rules; media tools
/// ride it like every effect tool).
struct RunGate;

impl CallGate for RunGate {
    fn decide<'a>(
        &'a self,
        _ctx: Arc<RunToolContext>,
        _prepared: &'a PreparedCall,
        _row: Option<&'a EffectRow>,
        _execution_id: &'a str,
    ) -> BoxFuture<'a, Decision> {
        Box::pin(async move { Decision::Run { reviewed: false } })
    }

    fn needs_person(
        &self,
        _ctx: &RunToolContext,
        _prepared: &PreparedCall,
        _spec: &ToolSpec,
        _execution_id: &str,
    ) -> bool {
        false
    }
}

struct StubProvider {
    id: &'static str,
    state: Arc<StubState>,
    image_edits: bool,
}

#[async_trait]
impl MediaProvider for StubProvider {
    fn id(&self) -> &'static str {
        self.id
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            images: true,
            video: true,
            offline: false,
            image_edits: self.image_edits,
        }
    }

    fn prices(&self) -> Prices {
        Prices {
            image_micros: 0,
            video_micros: 0,
        }
    }

    fn prices_listed(&self) -> Option<ListedPrices> {
        None
    }

    async fn image(
        &self,
        _prompt: &str,
        images: &[SourceImage],
        signal: &MediaSignal,
    ) -> Result<Output, MediaError> {
        signal.check()?;
        self.state.image_calls.fetch_add(1, Ordering::SeqCst);
        self.state
            .image_inputs
            .lock()
            .unwrap()
            .push(images.len());
        Ok(Output {
            bytes: b"\x89PNG\r\n\x1a\nstub-image".to_vec(),
            mime: "image/png",
            cost_micros: None,
        })
    }

    async fn start_video(
        &self,
        _prompt: &str,
        _signal: &MediaSignal,
    ) -> Result<VideoJob, MediaError> {
        self.state.video_starts.fetch_add(1, Ordering::SeqCst);
        Ok(VideoJob::Queued {
            id: "srv-1".to_owned(),
            progress: None,
        })
    }

    async fn poll_video(
        &self,
        id: &str,
        _signal: &MediaSignal,
    ) -> Result<VideoJob, MediaError> {
        Ok(VideoJob::Running {
            id: id.to_owned(),
            progress: Some(0.5),
        })
    }
}

struct Fx {
    org: String,
    space: String,
    user: String,
    bot: String,
    thread: String,
    task: String,
    run_id: String,
    attempt_id: String,
}

async fn seed(pool: &PgPool, tag: &str) -> Fx {
    let fx = Fx {
        org: format!("org_{tag}"),
        space: format!("space_{tag}"),
        user: format!("user_{tag}"),
        bot: format!("bot_{tag}"),
        thread: format!("thread_{tag}"),
        task: format!("task_{tag}"),
        run_id: format!("run_{tag}"),
        attempt_id: format!("attempt_{tag}"),
    };
    rakazo_db::public_tasks::ensure_run_schema(pool).await.unwrap();
    PgJobQueue::new(pool.clone()).migrate().await.unwrap();
    sqlx::query(r#"INSERT INTO "organization" (id, slug, name, "createdAt") VALUES ($1,$1,'T',now())"#)
        .bind(&fx.org).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO "user" (id, email, name, "createdAt", "updatedAt") VALUES ($1,$2,'T',now(),now())"#)
        .bind(&fx.user).bind(format!("{}@example.test", fx.user)).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO spaces (id, "organizationId", name) VALUES ($1,$2,'S')"#)
        .bind(&fx.space).bind(&fx.org).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO "member" (id, "organizationId", "userId", role, "createdAt") VALUES ($1,$2,$3,'owner',now())"#)
        .bind(format!("member_{}", fx.user)).bind(&fx.org).bind(&fx.user).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", "createdAt") VALUES ($1,$2,$3,$4,now())"#)
        .bind(format!("sm_{}", fx.user)).bind(&fx.space).bind(&fx.org).bind(&fx.user).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "createdAt", "updatedAt") VALUES ($1,$2,$3,'B','blue','shared',now(),now())"#)
        .bind(&fx.bot).bind(&fx.space).bind(&fx.user).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO threads (id, "spaceId", "userId", "botId", "createdAt") VALUES ($1,$2,$3,$4,now())"#)
        .bind(&fx.thread).bind(&fx.space).bind(&fx.user).bind(&fx.bot).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "createdAt", "updatedAt") VALUES ($1,$2,$3,$4,$5,'work','running',now(),now())"#)
        .bind(&fx.task).bind(&fx.space).bind(&fx.bot).bind(&fx.thread).bind(&fx.user).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId", status, trigger, "leaseOwner", "leaseFence", "createdAt", "updatedAt") VALUES ($1,$2,$3,$4,$5,$6,'running','user','worker-test',7,now(),now())"#)
        .bind(&fx.run_id).bind(&fx.space).bind(&fx.bot).bind(&fx.thread).bind(&fx.task).bind(&fx.user)
        .execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO attempts (id, "runId", fence, status, "startedAt") VALUES ($1,$2,7,'running',now())"#)
        .bind(&fx.attempt_id).bind(&fx.run_id).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO rakazo_runs (run_id, bot_id, thread_id, prompt, status, status_history, task_id, space_id, user_id, created_at, updated_at, trigger) VALUES ($1,$2,$3,'work','running','["running"]'::jsonb,$4,$5,$6,now(),now(),'user')"#)
        .bind(&fx.run_id).bind(&fx.bot).bind(&fx.thread).bind(&fx.task).bind(&fx.space).bind(&fx.user)
        .execute(pool).await.unwrap();
    fx
}

fn scope(fx: &Fx, trigger: &str, images_enabled: bool, video_enabled: bool) -> RunToolScope {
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
            trigger: trigger.to_owned(),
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
        media_images_enabled: images_enabled,
        media_video_enabled: video_enabled,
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

fn stub_deps(pool: &PgPool, stub: Arc<StubProvider>, render: Arc<FakeRender>) -> ToolDeps {
    let mut deps = ToolDeps::from_pool(pool.clone(), None);
    deps.hosted_media = Some(stub);
    deps.render = render;
    deps
}

async fn make_executor(
    pool: &PgPool,
    fx: &Fx,
    stub: Arc<StubProvider>,
    render: Arc<FakeRender>,
) -> (Arc<RunToolExecutor>, Arc<RunToolContext>) {
    let deps = stub_deps(pool, stub, render);
    let mut registrar = ToolRegistrar::default();
    media::register(&mut registrar, &deps);
    let ctx = Arc::new(RunToolContext::new(
        deps,
        scope(fx, "user", true, true),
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
        Arc::new(RunGate),
    ));
    (executor, ctx)
}

fn call(name: &str, args: Value, execution_id: &str) -> ToolCall {
    ToolCall {
        name: name.to_owned(),
        args,
        execution_id: execution_id.to_owned(),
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

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn offer_gating_hides_without_source_or_in_background() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "offer").await;
        for (trigger, images, video, expected) in [
            ("user", false, false, false),
            ("user", true, false, true),
            ("tickets", true, true, false),
            ("created", true, true, false),
            ("user", true, true, true),
        ] {
            let deps = ToolDeps::from_pool(pool.clone(), None);
            let mut registrar = ToolRegistrar::default();
            media::register(&mut registrar, &deps);
            let ctx = Arc::new(RunToolContext::new(
                deps,
                scope(&fx, trigger, images, video),
                AbortSignal::new(),
                BTreeSet::new(),
            ));
            let registry = Registry::build(registrar, ctx).await.expect("builds");
            assert_eq!(
                registry.offered.contains("generate_image"),
                expected && images,
                "image offer trigger={trigger} images={images} video={video}"
            );
            assert_eq!(
                registry.offered.contains("generate_video"),
                expected && video,
                "video offer trigger={trigger} images={images} video={video}"
            );
        }
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn image_completes_posts_and_replays_without_reasking() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "img").await;
        let state = Arc::new(StubState::default());
        let stub = Arc::new(StubProvider {
            id: "stub",
            state: Arc::clone(&state),
            image_edits: true,
        });
        let (executor, _ctx) = make_executor(&pool, &fx, stub, Arc::new(FakeRender::new())).await;
        let the_call = call(
            "generate_image",
            json!({ "prompt": "a red cat" }),
            "exec-img-1",
        );
        let outcome = executor.execute(the_call.clone()).await.unwrap();
        assert_eq!(outcome.value["status"], "completed", "{}", outcome.value);
        let artifact_id = outcome.value["artifactId"].as_str().expect("artifactId").to_owned();

        // A restart replays with fresh occurrences: the stored
        // row answers, the provider is not asked again (U1/J5).
        let (executor2, _ctx2) = make_executor(
            &pool,
            &fx,
            Arc::new(StubProvider {
                id: "stub",
                state: Arc::clone(&state),
                image_edits: true,
            }),
            Arc::new(FakeRender::new()),
        )
        .await;
        let replay = executor2.execute(the_call).await.unwrap();
        assert_eq!(replay.value["artifactId"], artifact_id);
        assert_eq!(state.image_calls.load(Ordering::SeqCst), 1, "provider asked once");

        let artifacts: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM artifacts WHERE \"spaceId\" = $1",
        )
        .bind(&fx.space)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(artifacts, 1);
        let messages: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM messages WHERE \"threadId\" = $1 AND role = 'bot'",
        )
        .bind(&fx.thread)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(messages, 1, "one posted picture message");
        let job_status: String = sqlx::query_scalar(
            r#"SELECT status FROM external_effects WHERE "runId" = $1 AND kind = 'media_generation_job' "#,
        )
        .bind(&fx.run_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(job_status, "media_completed");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn ninth_image_hits_the_per_run_limit() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "limit").await;
        sqlx::query(
            r#"INSERT INTO external_effects
                 (id, "spaceId", "runId", kind, "idempotencyKey", status, request, result, "createdAt", "updatedAt")
               SELECT 'job_lim_' || g, $1, $2, 'media_generation_job',
                      'media:' || $2 || ':image:' || g, 'media_submitting',
                      '{"tool":"generate_image","prompt":"p","executionId":"seeded"}'::jsonb,
                      '{"provider":"stub"}'::jsonb, now(), now()
               FROM generate_series(0,7) AS g"#,
        )
        .bind(&fx.space)
        .bind(&fx.run_id)
        .execute(&pool)
        .await
        .unwrap();
        let state = Arc::new(StubState::default());
        let stub = Arc::new(StubProvider {
            id: "stub",
            state: Arc::clone(&state),
            image_edits: true,
        });
        let (executor, _ctx) = make_executor(&pool, &fx, stub, Arc::new(FakeRender::new())).await;
        let outcome = executor
            .execute(call("generate_image", json!({ "prompt": "one more" }), "exec-lim-1"))
            .await
            .unwrap();
        assert!(
            error_text(&outcome.value).contains("limit reached (8 submissions per run)"),
            "{}",
            outcome.value
        );
        assert_eq!(state.image_calls.load(Ordering::SeqCst), 0);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn video_start_schedules_its_poll() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "vid").await;
        let state = Arc::new(StubState::default());
        let stub = Arc::new(StubProvider {
            id: "stub",
            state: Arc::clone(&state),
            image_edits: true,
        });
        let (executor, _ctx) = make_executor(&pool, &fx, stub, Arc::new(FakeRender::new())).await;
        let outcome = executor
            .execute(call("generate_video", json!({ "prompt": "a cat" }), "exec-vid-1"))
            .await
            .unwrap();
        assert_eq!(outcome.value["status"], "queued", "{}", outcome.value);
        let job_id = outcome.value["jobId"].as_str().expect("jobId").to_owned();
        assert_eq!(state.video_starts.load(Ordering::SeqCst), 1);

        let status: String = sqlx::query_scalar("SELECT status FROM external_effects WHERE id = $1")
            .bind(&job_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(status, "media_pending");
        let polls: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM rakazo_jobs WHERE task = 'media.poll' AND payload ->> 'jobId' = $1",
        )
        .bind(&job_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(polls, 1, "the poll was scheduled behind the start (J13)");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn poll_by_unknown_job_id_is_unavailable() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "unknown").await;
        let state = Arc::new(StubState::default());
        let stub = Arc::new(StubProvider {
            id: "stub",
            state: Arc::clone(&state),
            image_edits: true,
        });
        let (executor, _ctx) = make_executor(&pool, &fx, stub, Arc::new(FakeRender::new())).await;
        let outcome = executor
            .execute(call("generate_video", json!({ "jobId": "job_nope" }), "exec-unk-1"))
            .await
            .unwrap();
        assert_eq!(error_text(&outcome.value), "Video job is unavailable.");
    })
    .await;
}

async fn seed_picture_message(pool: &PgPool, fx: &Fx, tag: &str) -> String {
    let artifact = format!("art_{tag}");
    let message = format!("msg_{tag}");
    let key = format!(
        "{tag}-{}.png",
        &rakazo_auth::generate_session_token().expect("token")[..12]
    );
    let files = rakazo_db::artifact_files::ArtifactFiles::from_env();
    files
        .write_bytes(pool, None, &fx.space, &key, b"\x89PNG\r\n\x1a\nsource")
        .await
        .unwrap();
    sqlx::query(
        r#"INSERT INTO artifacts (id, "spaceId", "userId", "botId", name, "mimeType", size, hash, "storageKey", "createdAt")
           VALUES ($1,$2,$3,$4,'source.png','image/png',16,'h1',$5,now())"#,
    )
    .bind(&artifact)
    .bind(&fx.space)
    .bind(&fx.user)
    .bind(&fx.bot)
    .bind(&key)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO messages (id, "threadId", role, blocks, seq, "createdAt")
           VALUES ($1,$2,'user',$3,1,now())"#,
    )
    .bind(&message)
    .bind(&fx.thread)
    .bind(json!([
        {"kind": "image", "artifactId": artifact},
        {"kind": "image", "artifactId": "art_skip", "skipModel": true},
    ]))
    .execute(pool)
    .await
    .unwrap();
    message
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn edit_uses_the_attached_picture() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "edit").await;
        let message = seed_picture_message(&pool, &fx, "pic1").await;
        sqlx::query("UPDATE runs SET \"sourceMessageId\" = $1 WHERE id = $2")
            .bind(&message)
            .bind(&fx.run_id)
            .execute(&pool)
            .await
            .unwrap();
        let state = Arc::new(StubState::default());
        let stub = Arc::new(StubProvider {
            id: "stub",
            state: Arc::clone(&state),
            image_edits: true,
        });
        let fake = Arc::new(FakeRender::new());
        fake.script(
            "edit_picture",
            Ok(FakeOutcome {
                value: json!({ "mimeType": "image/png" }),
                parts: vec![b"\x89PNG\r\n\x1a\nedited".to_vec()],
            }),
        )
        .await;
        let mut deps = stub_deps(&pool, stub, Arc::clone(&fake));
        deps.files = rakazo_db::artifact_files::ArtifactFiles::from_env();
        let mut registrar = ToolRegistrar::default();
        media::register(&mut registrar, &deps);
        let mut the_scope = scope(&fx, "user", true, true);
        the_scope.run.source_message_id = Some(message);
        let ctx = Arc::new(RunToolContext::new(deps, the_scope, AbortSignal::new(), BTreeSet::new()));
        let registry = Registry::build(registrar, Arc::clone(&ctx)).await.expect("builds");
        ctx.set_offered(registry.offered.clone());
        let executor = Arc::new(RunToolExecutor::new(
            Arc::clone(&ctx),
            Arc::new(registry),
            Arc::new(Occurrences::new()),
            Arc::new(RunGate),
        ));
        let outcome = executor
            .execute(call(
                "generate_image",
                json!({ "prompt": "make it blue", "use_attached_images": true }),
                "exec-edit-1",
            ))
            .await
            .unwrap();
        assert_eq!(outcome.value["status"], "completed", "{}", outcome.value);
        let inputs = state.image_inputs.lock().unwrap().clone();
        assert_eq!(inputs, vec![1], "one edited picture reached the provider");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn edit_declined_recipient_reads_no_picture() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "decl").await;
        let message = seed_picture_message(&pool, &fx, "pic2").await;
        // The stub answers as provider `openai`, whose recipient
        // key the member declined (ACC-7).
        let recipient = ai_recipient("openai", "model", None).expect("openai recipient");
        sqlx::query(
            r#"INSERT INTO ai_data_declines ("userId", "spaceId", "recipientKey", version, "declinedAt")
               VALUES ($1,$2,$3,$4,now())"#,
        )
        .bind(&fx.user)
        .bind(&fx.space)
        .bind(&recipient.key)
        .bind(AI_DISCLOSURE_VERSION)
        .execute(&pool)
        .await
        .unwrap();
        let state = Arc::new(StubState::default());
        let stub = Arc::new(StubProvider {
            id: "openai",
            state: Arc::clone(&state),
            image_edits: true,
        });
        let fake = Arc::new(FakeRender::new());
        fake.script(
            "edit_picture",
            Ok(FakeOutcome {
                value: json!({ "mimeType": "image/png" }),
                parts: vec![b"edited".to_vec()],
            }),
        )
        .await;
        let mut deps = stub_deps(&pool, stub, Arc::clone(&fake));
        deps.files = rakazo_db::artifact_files::ArtifactFiles::from_env();
        let mut registrar = ToolRegistrar::default();
        media::register(&mut registrar, &deps);
        let mut the_scope = scope(&fx, "user", true, true);
        the_scope.run.source_message_id = Some(message);
        let ctx = Arc::new(RunToolContext::new(deps, the_scope, AbortSignal::new(), BTreeSet::new()));
        let registry = Registry::build(registrar, Arc::clone(&ctx)).await.expect("builds");
        ctx.set_offered(registry.offered.clone());
        let executor = Arc::new(RunToolExecutor::new(
            Arc::clone(&ctx),
            Arc::new(registry),
            Arc::new(Occurrences::new()),
            Arc::new(RunGate),
        ));
        let outcome = executor
            .execute(call(
                "generate_image",
                json!({ "prompt": "make it blue", "use_attached_images": true }),
                "exec-decl-1",
            ))
            .await
            .unwrap();
        assert_eq!(error_text(&outcome.value), "Media generation is unavailable.");
        assert_eq!(state.image_calls.load(Ordering::SeqCst), 0, "provider never asked");
        assert!(fake.calls().await.is_empty(), "no picture was read or converted");
        let jobs: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM external_effects WHERE \"runId\" = $1 AND kind = 'media_generation_job'",
        )
        .bind(&fx.run_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(jobs, 0, "no submission slot was taken");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn recover_reads_the_saved_job() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "rec").await;
        sqlx::query(
            r#"INSERT INTO external_effects
                 (id, "spaceId", "runId", kind, "idempotencyKey", status, request, result, "createdAt", "updatedAt")
               VALUES ('job_rec', $1, $2, 'media_generation_job', 'media:rec:0', 'media_completed',
                       '{"tool":"generate_image","prompt":"p","executionId":"exec-rec","mediaSource":{"kind":"hosted"}}'::jsonb,
                       '{"provider":"stub","artifactId":"art_rec"}'::jsonb, now(), now())"#,
        )
        .bind(&fx.space)
        .bind(&fx.run_id)
        .execute(&pool)
        .await
        .unwrap();
        let state = Arc::new(StubState::default());
        let stub = Arc::new(StubProvider {
            id: "stub",
            state: Arc::clone(&state),
            image_edits: true,
        });
        let deps = stub_deps(&pool, stub, Arc::new(FakeRender::new()));
        let mut registrar = ToolRegistrar::default();
        media::register(&mut registrar, &deps);
        let (specs, _sources) = registrar.into_parts();
        let spec = specs
            .iter()
            .find(|s| s.name.as_ref() == "generate_image")
            .expect("image spec");
        let recover = spec.recover.clone().expect("recover hook registered");
        let ctx = Arc::new(RunToolContext::new(
            deps,
            scope(&fx, "user", true, true),
            AbortSignal::new(),
            BTreeSet::new(),
        ));
        let recovered = recover(
            Arc::clone(&ctx),
            call("generate_image", json!({ "prompt": "p" }), "exec-rec"),
        )
        .await
        .unwrap()
        .expect("saved job answers");
        assert_eq!(recovered.value["status"], "completed");
        assert_eq!(recovered.value["artifactId"], "art_rec");
        assert_eq!(state.image_calls.load(Ordering::SeqCst), 0, "nothing re-asked");

        let miss = recover(
            Arc::clone(&ctx),
            call("generate_image", json!({ "prompt": "p" }), "exec-none"),
        )
        .await
        .unwrap();
        assert!(miss.is_none(), "nothing saved settles uncertain");
    })
    .await;
}
