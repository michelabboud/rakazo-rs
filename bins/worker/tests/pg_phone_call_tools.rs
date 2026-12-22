#![allow(dead_code, clippy::too_many_arguments)]

//! MTG-16 gated PG acceptance: the `place_call` and
//! `read_phone_call` tools (prepare H7, gate modes H8),
//! the turn-load offer flags (H4, H5), and the
//! `phone_call.recover` job (H23, H24) over the emulator.

use std::collections::HashSet;
use std::sync::Arc;

use serde_json::{Value, json};
use sqlx::PgPool;

use rakazo_adapters::telephony::TelephonyEmulator;
use rakazo_adapters::tools_executor::approval_pause_from_result;
use rakazo_adapters::types::AbortSignal;
use rakazo_core::telephony::TelephonyLimits;
use rakazo_db::approval_settings::{AutoReviewPreference, AutoReviewUpdate, MemberScope, save_preference};
use rakazo_db::phone_call_service::{PhoneCallService, PlaceCallRun};
use rakazo_db::queue::{ClaimedJob, PgJobQueue};
use rakazo_db::run_history::RunWrite;
use rakazo_worker::dispatch::JobContext;
use rakazo_worker::queue::WorkerQueue;
use rakazo_worker::phone_calls;
use rakazo_worker::run_tools::context::{
    RunLease, RunScope, RunSource, RunToolContext, RunToolScope, ToolDeps,
};
use rakazo_worker::run_tools::execute::RunToolExecutor;
use rakazo_worker::run_tools::gate::decide::PersonGate;
use rakazo_worker::run_tools::occurrence::Occurrences;
use rakazo_worker::run_tools::phone_calls as phone_tools;
use rakazo_worker::run_tools::registry::{Registry, ToolRegistrar};
use rakazo_worker::run_tools::reply::{PreparedCall, ToolCall, ToolError};

#[path = "../../api/src/pg_test_schema.rs"]
mod pg_test_schema;

fn test_url() {
    std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test");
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
    user2: String,
    space: String,
    bot: String,
    thread: String,
    task: String,
    run_id: String,
}

async fn seed(pool: &PgPool, tag: &str) -> Fx {
    let run = nonce();
    let fx = Fx {
        org: format!("org_{tag}_{run}"),
        user: format!("user_{tag}_{run}"),
        user2: format!("user2_{tag}_{run}"),
        space: format!("space_{tag}_{run}"),
        bot: format!("bot_{tag}_{run}"),
        thread: format!("thread_{tag}_{run}"),
        task: format!("task_{tag}_{run}"),
        run_id: format!("run_{tag}_{run}"),
    };
    sqlx::query(r#"INSERT INTO "organization" (id, slug, name, "createdAt") VALUES ($1, $1, $1, now())"#)
        .bind(&fx.org).execute(pool).await.unwrap();
    for user in [&fx.user, &fx.user2] {
        sqlx::query(r#"INSERT INTO "user" (id, email, name, "createdAt", "updatedAt") VALUES ($1, $2, $1, now(), now())"#)
            .bind(user).bind(format!("{user}@example.test")).execute(pool).await.unwrap();
        sqlx::query(r#"INSERT INTO "member" (id, "organizationId", "userId", role, "createdAt") VALUES ($1, $2, $3, 'owner', now())"#)
            .bind(format!("member_{user}")).bind(&fx.org).bind(user).execute(pool).await.unwrap();
    }
    sqlx::query(r#"INSERT INTO spaces (id, "organizationId", name) VALUES ($1, $2, 'S')"#)
        .bind(&fx.space).bind(&fx.org).execute(pool).await.unwrap();
    for (id, user) in [(format!("sm_{}", fx.user), fx.user.clone()), (format!("sm2_{}", fx.user2), fx.user2.clone())] {
        sqlx::query(r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", "createdAt") VALUES ($1, $2, $3, $4, now())"#)
            .bind(&id).bind(&fx.space).bind(&fx.org).bind(&user).execute(pool).await.unwrap();
    }
    sqlx::query(r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "createdAt", "updatedAt") VALUES ($1, $2, $3, 'B', 'blue', 'shared', now(), now())"#)
        .bind(&fx.bot).bind(&fx.space).bind(&fx.user).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO threads (id, "spaceId", "userId", "botId", "createdAt") VALUES ($1, $2, $3, $4, now())"#)
        .bind(&fx.thread).bind(&fx.space).bind(&fx.user).bind(&fx.bot).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "createdAt", "updatedAt") VALUES ($1, $2, $3, $4, $5, 'work', 'running', now(), now())"#)
        .bind(&fx.task).bind(&fx.space).bind(&fx.bot).bind(&fx.thread).bind(&fx.user).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId", status, trigger, "leaseOwner", "leaseFence", "createdAt", "updatedAt") VALUES ($1, $2, $3, $4, $5, $6, 'running', 'user', 'worker-test', 7, now(), now())"#)
        .bind(&fx.run_id).bind(&fx.space).bind(&fx.bot).bind(&fx.thread).bind(&fx.task).bind(&fx.user).execute(pool).await.unwrap();
    fx
}

fn scope(fx: &Fx, user: &str, thread: &str) -> RunToolScope {
    RunToolScope {
        run: RunScope {
            run_id: fx.run_id.clone(),
            task_id: Some(fx.task.clone()),
            attempt_id: None,
            space_id: fx.space.clone(),
            organization_id: fx.org.clone(),
            bot_id: fx.bot.clone(),
            bot_name: "B".to_owned(),
            bot_owner_id: fx.user.clone(),
            user_id: user.to_owned(),
            thread_id: thread.to_owned(),
            group_id: None,
            private_member_id: None,
            trigger: "user".to_owned(),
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
        media_images_enabled: false,
        media_video_enabled: false,
        has_teammates: false,
        agent_connections_enabled: false,
        payment_wallet_connected: false,
        has_groups: false,
        group_reply_optional: false,
        cloud_agent_configured: false,
        cloud_agent_cleanup: false,
        phone_read_enabled: true,
        phone_place_enabled: true,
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

fn service(pool: &PgPool, emulator: Arc<TelephonyEmulator>) -> Arc<PhoneCallService> {
    let svc = PhoneCallService::new(
        pool.clone(),
        None,
        Arc::new(PgJobQueue::new(pool.clone())),
        emulator,
        "https://example.test".to_owned(),
        TelephonyLimits {
            max_numbers: 50,
            daily_calls: 10,
            max_call_minutes: 60,
        },
        None,
    );
    svc.set_bridge_ready(true);
    Arc::new(svc)
}

async fn make_ctx(
    pool: &PgPool,
    svc: Arc<PhoneCallService>,
    scope: RunToolScope,
) -> (Arc<RunToolContext>, Arc<Registry>) {
    let deps = ToolDeps::from_pool(pool.clone(), None).with_phone_calls(Some(svc));
    let mut registrar = ToolRegistrar::default();
    phone_tools::register(&mut registrar, &deps);
    let ctx = Arc::new(RunToolContext::new(
        deps,
        scope,
        AbortSignal::new(),
        std::collections::BTreeSet::new(),
    ));
    let registry = Registry::build(registrar, Arc::clone(&ctx)).await.expect("registry builds");
    ctx.set_offered(registry.offered.clone());
    (ctx, Arc::new(registry))
}

fn call(name: &str, args: Value, effect_key: &str) -> ToolCall {
    ToolCall {
        name: name.to_owned(),
        args,
        execution_id: format!("exec-{}", nonce()),
        effect_id: None,
        effect_key: effect_key.to_owned(),
        observer: None,
        previously_started: false,
    }
}

fn valid_args() -> Value {
    json!({
        "to": "+1 (800) 555-0134",
        "name": "  Acme Bank support  ",
        "goal": "  Ask why the card was charged twice  ",
        "facts": [{ "label": "  Order", "value": "  42  " }],
    })
}

async fn call_count(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM phone_calls").fetch_one(pool).await.unwrap()
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn prepare_canonicalizes_and_handler_places_once() {
    test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "tools1").await;
        let emulator = Arc::new(TelephonyEmulator::new());
        let svc = service(&pool, emulator.clone());
        let (ctx, registry) = make_ctx(&pool, svc.clone(), scope(&fx, &fx.user.clone(), &fx.thread.clone())).await;
        let spec = registry.spec("place_call").expect("place_call registered");

        // Prepare: canonical form, card shows exactly that.
        let prepared = spec.prepare.as_ref().unwrap()(
            Arc::clone(&ctx),
            PreparedCall::from_call(&call("place_call", valid_args(), "effect-1")),
        )
        .await
        .expect("prepare accepts");
        assert_eq!(prepared.args["to"], "+18005550134");
        assert_eq!(prepared.args["name"], "Acme Bank support");
        assert_eq!(prepared.args["facts"][0]["value"], "42");
        assert_eq!(prepared.effect_request, prepared.args);
        let card = prepared.card.expect("approval card");
        assert_eq!(card.title, "Call Acme Bank support at (800) 555-0134?");
        assert!(card.lines.iter().any(|l| l == "Goal: Ask why the card was charged twice"), "{card:?}");
        assert!(card.lines.iter().any(|l| l == "Sets up a phone number for your calls."), "new line named: {card:?}");

        // Invalid input refuses in prepare, before any effect.
        let bad = spec.prepare.as_ref().unwrap()(
            Arc::clone(&ctx),
            PreparedCall::from_call(&call("place_call", json!({ "to": "123", "name": "X", "goal": "Y" }), "effect-bad")),
        )
        .await
        .expect_err("prepare refuses a bad number");
        assert!(matches!(&bad, ToolError::Refused { message, .. } if message.contains("area code")), "{bad:?}");
        assert_eq!(call_count(&pool).await, 0);

        // The handler places with the prepared (stored) input.
        let reply = (spec.handler)(
            Arc::clone(&ctx),
            call("place_call", prepared.args.clone(), "effect-1"),
        )
        .await
        .expect("handler places");
        let call_id = reply.value["callId"].as_str().expect("callId").to_owned();
        assert_eq!(reply.value["status"], "dialing");
        assert_eq!(emulator.calls.lock().unwrap().len(), 1);
        assert_eq!(call_count(&pool).await, 1);

        // A retry with different model input but the same
        // effect key finds the same call; nothing dials twice.
        let other = json!({ "to": "+14165550199", "name": "Someone else", "goal": "Other" });
        let retry = (spec.handler)(Arc::clone(&ctx), call("place_call", other, "effect-1"))
            .await
            .expect("retry returns the call");
        assert_eq!(retry.value["callId"], call_id);
        assert_eq!(emulator.calls.lock().unwrap().len(), 1, "no second dial");

        // read_phone_call in the placing chat.
        let read_spec = registry.spec("read_phone_call").expect("read registered");
        let view = (read_spec.handler)(
            Arc::clone(&ctx),
            call("read_phone_call", json!({ "call_id": call_id }), "read-1"),
        )
        .await
        .expect("read works");
        assert_eq!(view.value["status"], "dialing");
        assert_eq!(view.value["to"], "Acme Bank support (+18005550134)");

        // From another chat the call does not exist.
        let (ctx2, registry2) = make_ctx(
            &pool,
            svc.clone(),
            scope(&fx, &fx.user.clone(), "thread-elsewhere"),
        )
        .await;
        let read2 = registry2.spec("read_phone_call").unwrap();
        let err = (read2.handler)(
            ctx2,
            call("read_phone_call", json!({ "call_id": call_id }), "read-2"),
        )
        .await
        .expect_err("other chat cannot read");
        assert!(matches!(&err, ToolError::Failed(text) if text == "No call with that id."), "{err:?}");
    })
    .await;
}

async fn set_never_mode(pool: &PgPool, fx: &Fx) {
    let mut tx = pool.begin().await.unwrap();
    save_preference(
        &mut tx,
        &MemberScope { user_id: &fx.user, space_id: &fx.space },
        AutoReviewUpdate { enabled: None, skip_approvals: Some(true) },
        AutoReviewPreference { enabled: true, skip_approvals: false },
        None,
        None,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn gate_modes_for_place_call() {
    test_url();
    pg_test_schema::with_schema(async |pool| {
        // Ask (default): pauses with the canonical stored
        // request; the handler has not run.
        let fx = seed(&pool, "gateask").await;
        let emulator = Arc::new(TelephonyEmulator::new());
        let svc = service(&pool, emulator.clone());
        let (ctx, registry) = make_ctx(&pool, svc.clone(), scope(&fx, &fx.user.clone(), &fx.thread.clone())).await;
        let executor = Arc::new(RunToolExecutor::new(
            Arc::clone(&ctx),
            registry,
            Arc::new(Occurrences::new()),
            Arc::new(PersonGate::new(None)),
        ));
        let outcome = executor.execute(call("place_call", valid_args(), "effect-ask")).await.unwrap();
        assert!(approval_pause_from_result(&outcome.value).is_some(), "ask pauses: {}", outcome.value);
        assert_eq!(call_count(&pool).await, 0, "nothing placed while asking");
        assert_eq!(emulator.calls.lock().unwrap().len(), 0);
        let stored: Value = sqlx::query_scalar(
            r#"SELECT request FROM external_effects WHERE "runId" = $1 AND kind = 'place_call'"#,
        )
        .bind(&fx.run_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(stored["to"], "+18005550134", "stored input is canonical: {stored}");

        // Never ask + tainted run (outside text entered):
        // refused, handler never runs (H8).
        let fx2 = seed(&pool, "gatenever").await;
        set_never_mode(&pool, &fx2).await;
        let emulator2 = Arc::new(TelephonyEmulator::new());
        let svc2 = service(&pool, emulator2.clone());
        let (ctx2, registry2) = make_ctx(&pool, svc2, scope(&fx2, &fx2.user.clone(), &fx2.thread.clone())).await;
        ctx2.state.taint();
        let executor2 = Arc::new(RunToolExecutor::new(
            Arc::clone(&ctx2),
            registry2,
            Arc::new(Occurrences::new()),
            Arc::new(PersonGate::new(None)),
        ));
        let outcome = executor2.execute(call("place_call", valid_args(), "effect-never")).await.unwrap();
        let error = outcome.value.get("error").and_then(Value::as_str).unwrap_or_default().to_owned();
        assert!(error.contains("place_call"), "refusal names the tool: {error}");
        assert_eq!(emulator2.calls.lock().unwrap().len(), 0, "handler never ran");
        let mine: i64 = sqlx::query_scalar(r#"SELECT count(*) FROM phone_calls WHERE "threadId" = $1"#)
            .bind(&fx2.thread).fetch_one(&pool).await.unwrap();
        assert_eq!(mine, 0);

        // Never ask, clean owner-started run: runs without asking.
        let fx3 = seed(&pool, "gateclean").await;
        set_never_mode(&pool, &fx3).await;
        let (ctx3, registry3) = make_ctx(
            &pool,
            service(&pool, emulator2.clone()),
            scope(&fx3, &fx3.user.clone(), &fx3.thread.clone()),
        )
        .await;
        let executor3 = Arc::new(RunToolExecutor::new(
            Arc::clone(&ctx3),
            registry3,
            Arc::new(Occurrences::new()),
            Arc::new(PersonGate::new(None)),
        ));
        let outcome = executor3.execute(call("place_call", valid_args(), "effect-clean")).await.unwrap();
        assert!(approval_pause_from_result(&outcome.value).is_none(), "clean never-ask runs: {}", outcome.value);
        assert_eq!(emulator2.calls.lock().unwrap().len(), 1, "outcome: {}", outcome.value);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn offer_flags_and_recover_job() {
    test_url();
    // SAFETY: this test owns the process env (serial suite).
    unsafe {
        std::env::set_var("TELEPHONY_PROVIDER", "emulator");
    }
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "flags").await;
        // A default OpenAI voice connection (realtime-capable).
        let cipher = rakazo_auth::secret_seal::seal_secret("env:test", "voice-key", "voice-key");
        sqlx::query(r#"INSERT INTO secrets (id, "userId", "spaceId", kind, ciphertext, "createdAt") VALUES ($1, $2, NULL, 'voice-credential', $3, now())"#)
            .bind("secret-voice-flags").bind(&fx.user).bind(&cipher).execute(&pool).await.unwrap();
        sqlx::query(r#"INSERT INTO user_voice_credentials (id, "userId", provider, "secretId", "updatedAt") VALUES ('voice-cred-flags', $1, 'openai', 'secret-voice-flags', now())"#)
            .bind(&fx.user).execute(&pool).await.unwrap();
        sqlx::query(r#"INSERT INTO user_voice_preferences ("userId", "credentialId", "voiceId", "isDefault", "updatedAt") VALUES ($1, 'voice-cred-flags', 'marin', true, now())"#)
            .bind(&fx.user).execute(&pool).await.unwrap();

        let mut conn = pool.acquire().await.unwrap();
        let base = phone_tools::OfferInput {
            user_id: &fx.user,
            space_id: &fx.space,
            bot_owner_id: &fx.user,
            group_id: None,
            outside: false,
            non_owner_chat: false,
            trigger: "user",
            owner_started: true,
            voice_call: false,
        };
        assert_eq!(phone_tools::offer_flags(&mut conn, &base).await.unwrap(), (true, true));
        let during = phone_tools::OfferInput { voice_call: true, ..phone_tools::OfferInput {
            user_id: &fx.user, space_id: &fx.space, bot_owner_id: &fx.user, group_id: None,
            outside: false, non_owner_chat: false, trigger: "user", owner_started: true, voice_call: true,
        }};
        assert_eq!(phone_tools::offer_flags(&mut conn, &during).await.unwrap(), (true, false));
        let wake = phone_tools::OfferInput {
            trigger: "phone_call", owner_started: false,
            ..phone_tools::OfferInput {
                user_id: &fx.user, space_id: &fx.space, bot_owner_id: &fx.user, group_id: None,
                outside: false, non_owner_chat: false, trigger: "phone_call", owner_started: false, voice_call: false,
            }
        };
        assert_eq!(phone_tools::offer_flags(&mut conn, &wake).await.unwrap(), (true, false), "wake reads, never places");
        let stranger = phone_tools::OfferInput {
            user_id: &fx.user2,
            ..phone_tools::OfferInput {
                user_id: &fx.user2, space_id: &fx.space, bot_owner_id: &fx.user, group_id: None,
                outside: false, non_owner_chat: false, trigger: "user", owner_started: true, voice_call: false,
            }
        };
        assert_eq!(phone_tools::offer_flags(&mut conn, &stranger).await.unwrap(), (false, false));

        // The recover job settles a call the provider ended
        // while its holder was gone, once.
        let emulator = Arc::new(TelephonyEmulator::new());
        let svc = service(&pool, emulator.clone());
        let run = PlaceCallRun {
            id: fx.run_id.clone(),
            space_id: fx.space.clone(),
            user_id: fx.user.clone(),
            bot_id: fx.bot.clone(),
            thread_id: fx.thread.clone(),
        };
        let write = RunWrite {
            run_id: &fx.run_id,
            space_id: &fx.space,
            thread_id: &fx.thread,
            bot_id: &fx.bot,
            lease: Some(("worker-test", 7)),
        };
        let input = rakazo_db::phone_call_service::canonical_place_call(&valid_args()).unwrap();
        let call_id = match svc.place(&run, &input, "effect-job", &write).await.unwrap() {
            rakazo_db::phone_call_service::PlaceOutcome::Placed { call_id, .. } => call_id,
            other => panic!("{other:?}"),
        };
        // The provider ends the call (emulator agrees).
        {
            let external = emulator.calls.lock().unwrap().values().next().unwrap().external_id.clone();
            rakazo_adapters::telephony::TelephonyProvider::hang_up(&*emulator, &external)
            .await
            .unwrap();
        }
        let handler = phone_calls::recover_handler(Some(svc.clone()));
        let job = ClaimedJob {
            id: 1,
            name: phone_calls::TASK.to_owned(),
            payload: json!({ "callId": call_id }),
            queue_name: None,
            attempts: 0,
            max_attempts: 3,
            replace_key: None,
            locked_by: "test-worker".to_owned(),
        };
        let ctx = JobContext {
            worker_id: "test-worker".to_owned(),
            stopping: AbortSignal::new(),
            drain: AbortSignal::new(),
            queue: Arc::new(WorkerQueue::pg(PgJobQueue::new(pool.clone()))),
        };
        let outcome = handler(ctx.clone(), job.clone()).await.expect("recover acks");
        assert!(matches!(outcome, rakazo_worker::dispatch::HandlerOutcome::Ack));
        let status: String = sqlx::query_scalar("SELECT status FROM phone_calls WHERE id = $1")
            .bind(&call_id).fetch_one(&pool).await.unwrap();
        assert_eq!(status, "ended");
        let wakes: i64 = sqlx::query_scalar(r#"SELECT count(*) FROM runs WHERE trigger = 'phone_call' AND "clientNonce" = $1"#)
            .bind(format!("phone-call-wake:{call_id}")).fetch_one(&pool).await.unwrap();
        assert_eq!(wakes, 1);
        handler(ctx, job).await.expect("second recover acks");
        let wakes: i64 = sqlx::query_scalar(r#"SELECT count(*) FROM runs WHERE trigger = 'phone_call' AND "clientNonce" = $1"#)
            .bind(format!("phone-call-wake:{call_id}")).fetch_one(&pool).await.unwrap();
        assert_eq!(wakes, 1, "settles once");

        // Without a service the job fails so it is retried.
        let bare = phone_calls::recover_handler(None);
        let job2 = ClaimedJob {
            payload: json!({ "callId": call_id }),
            ..job_row()
        };
        assert!(bare(job_ctx(&pool), job2).await.is_err());
    })
    .await;
}

fn job_row() -> ClaimedJob {
    ClaimedJob {
        id: 2,
        name: phone_calls::TASK.to_owned(),
        payload: json!({}),
        queue_name: None,
        attempts: 0,
        max_attempts: 3,
        replace_key: None,
        locked_by: "test-worker".to_owned(),
    }
}

fn job_ctx(pool: &PgPool) -> JobContext {
    JobContext {
        worker_id: "test-worker".to_owned(),
        stopping: AbortSignal::new(),
        drain: AbortSignal::new(),
        queue: Arc::new(WorkerQueue::pg(PgJobQueue::new(pool.clone()))),
    }
}
