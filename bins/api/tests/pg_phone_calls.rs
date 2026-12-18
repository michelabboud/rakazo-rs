#![allow(dead_code, clippy::too_many_arguments)]

//! MTG-16 gated PG acceptance: placing calls, the status
//! line, holding, ending once, recovery, transcript caps,
//! paused-space finish, the provider webhooks, and the
//! three procedures' access rules. The emulator and a fake
//! provider stand in for the network; cases mirror
//! `phone-call-service.postgres.test.ts`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

use rakazo_adapters::telephony::{TelephonyEmulator, TwilioConfig, TwilioTelephonyProvider};
use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_core::telephony::{
    BoughtNumber, LineSpeaker, ObservationStatus, PhoneCallLine, PhoneCallObservation,
    PhoneStreamTarget, PlacePhoneCallRequest,
    TelephonyFuture, TelephonyLimits, TelephonyProvider, WebhookVerdict,
};
use rakazo_contracts::ids::Actor;
use rakazo_db::phone_call_service::{
    PhoneCallActor, PhoneCallError, PhoneCallService, PlaceCallInput, PlaceCallRun, PlaceOutcome,
};
use rakazo_db::phone_calls as repo;
use rakazo_db::queue::PgJobQueue;
use rakazo_db::run_history::RunWrite;
use rakazo_api::auth_guard::ActorContext;

#[path = "../src/pg_test_schema.rs"]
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
    space2: String,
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
        space2: format!("space2_{tag}_{run}"),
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
    for space in [&fx.space, &fx.space2] {
        sqlx::query(r#"INSERT INTO spaces (id, "organizationId", name) VALUES ($1, $2, 'S')"#)
            .bind(space).bind(&fx.org).execute(pool).await.unwrap();
    }
    for (id, space, user) in [
        (format!("sm_{}", fx.user), fx.space.clone(), fx.user.clone()),
        (format!("sm2_{}", fx.user2), fx.space.clone(), fx.user2.clone()),
        (format!("smx_{}", fx.user), fx.space2.clone(), fx.user.clone()),
    ] {
        sqlx::query(r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", "createdAt") VALUES ($1, $2, $3, $4, now())"#)
            .bind(&id).bind(&space).bind(&fx.org).bind(&user).execute(pool).await.unwrap();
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

fn write_for<'a>(fx: &'a Fx) -> RunWrite<'a> {
    RunWrite {
        run_id: &fx.run_id,
        space_id: &fx.space,
        thread_id: &fx.thread,
        bot_id: &fx.bot,
        lease: Some(("worker-test", 7)),
    }
}

fn run_for(fx: &Fx) -> PlaceCallRun {
    PlaceCallRun {
        id: fx.run_id.clone(),
        space_id: fx.space.clone(),
        user_id: fx.user.clone(),
        bot_id: fx.bot.clone(),
        thread_id: fx.thread.clone(),
    }
}

fn input() -> PlaceCallInput {
    PlaceCallInput {
        to: "+18005550134".to_owned(),
        name: "Acme Bank support".to_owned(),
        goal: "Ask why the card was charged twice".to_owned(),
        facts: vec![rakazo_core::telephony::PhoneCallFact {
            label: "Account holder".to_owned(),
            value: "Sam Example".to_owned(),
        }],
        language: None,
    }
}

fn service(
    pool: &PgPool,
    telephony: Arc<dyn TelephonyProvider>,
    space_ids: Option<std::collections::HashSet<String>>,
) -> Arc<PhoneCallService> {
    let svc = PhoneCallService::new(
        pool.clone(),
        None,
        Arc::new(PgJobQueue::new(pool.clone())),
        telephony,
        "https://example.test".to_owned(),
        TelephonyLimits {
            max_numbers: 50,
            daily_calls: 10,
            max_call_minutes: 60,
        },
        space_ids,
    );
    svc.set_bridge_ready(true);
    Arc::new(svc)
}

async fn place_ok(svc: &PhoneCallService, fx: &Fx, effect: &str) -> String {
    match svc.place(&run_for(fx), &input(), effect, &write_for(fx)).await.unwrap() {
        PlaceOutcome::Placed { call_id, .. } => call_id,
        PlaceOutcome::Refused(text) => panic!("place refused: {text}"),
    }
}

async fn call_row(pool: &PgPool, id: &str) -> repo::PhoneCallRow {
    let mut conn = pool.acquire().await.unwrap();
    repo::find_by_id(&mut conn, None, id).await.unwrap().expect("call row")
}

async fn wake_count(pool: &PgPool, call_id: &str) -> i64 {
    sqlx::query_scalar(
        r#"SELECT count(*) FROM runs WHERE trigger = 'phone_call' AND "clientNonce" = $1"#,
    )
    .bind(format!("phone-call-wake:{call_id}"))
    .fetch_one(pool)
    .await
    .unwrap()
}


/// A provider with controllable failures (hang-up refusal,
/// reported status), recording what the service asked of it.
#[derive(Default)]
struct FakeInner {
    fail_hangup: bool,
    get_status: Option<ObservationStatus>,
    calls: Vec<PlacePhoneCallRequest>,
    hangups: Vec<String>,
    redirects: Vec<(String, PhoneStreamTarget)>,
    numbers_bought: u32,
    released: Vec<String>,
}

struct FakeTelephony {
    inner: Mutex<FakeInner>,
    codec: TwilioMediaCodec,
}

use rakazo_adapters::telephony::TwilioMediaCodec;

impl FakeTelephony {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(FakeInner::default()),
            codec: TwilioMediaCodec,
        })
    }
}

impl TelephonyProvider for FakeTelephony {
    fn provider_id(&self) -> &str {
        "fake"
    }
    fn offline(&self) -> bool {
        true
    }
    fn media(&self) -> &dyn rakazo_core::telephony::PhoneMediaCodec {
        &self.codec
    }
    fn buy_number<'a>(&'a self, _voice_url: String, _deadline: Duration) -> TelephonyFuture<'a, Result<BoughtNumber, String>> {
        Box::pin(async move {
            let mut inner = self.inner.lock().unwrap();
            inner.numbers_bought += 1;
            let n = inner.numbers_bought;
            Ok(BoughtNumber {
                external_id: format!("PN-fake-{n}"),
                number: format!("+1555000{n:04}"),
            })
        })
    }
    fn release_number<'a>(&'a self, external_id: String, _deadline: Duration) -> TelephonyFuture<'a, Result<(), String>> {
        Box::pin(async move {
            self.inner.lock().unwrap().released.push(external_id);
            Ok(())
        })
    }
    fn place_call<'a>(&'a self, request: PlacePhoneCallRequest, _deadline: Duration) -> TelephonyFuture<'a, Result<String, String>> {
        Box::pin(async move {
            let mut inner = self.inner.lock().unwrap();
            inner.calls.push(request);
            Ok(format!("CA-fake-{}", inner.calls.len()))
        })
    }
    fn redirect_call<'a>(&'a self, external_id: String, stream: PhoneStreamTarget, _deadline: Duration) -> TelephonyFuture<'a, Result<(), String>> {
        Box::pin(async move {
            self.inner.lock().unwrap().redirects.push((external_id, stream));
            Ok(())
        })
    }
    fn hang_up<'a>(&'a self, external_id: String, _deadline: Duration) -> TelephonyFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let inner = self.inner.lock().unwrap();
            if inner.fail_hangup {
                return Err("Telephony provider returned HTTP 500".to_owned());
            }
            drop(inner);
            self.inner.lock().unwrap().hangups.push(external_id);
            Ok(())
        })
    }
    fn get_call<'a>(&'a self, external_id: String, _deadline: Duration) -> TelephonyFuture<'a, Result<Option<PhoneCallObservation>, String>> {
        Box::pin(async move {
            let status = self.inner.lock().unwrap().get_status;
            Ok(status.map(|status| PhoneCallObservation {
                external_id: external_id.clone(),
                status,
                duration_seconds: Some(42),
            }))
        })
    }
    fn inbound_response(&self, message: &str) -> (String, String) {
        ("text/plain".to_owned(), message.to_owned())
    }
    fn verify_webhook(&self, _url: &str, body: &str, _signature: Option<&str>) -> WebhookVerdict {
        rakazo_adapters::telephony::status_callback_observation(&rakazo_adapters::telephony::parse_form_body(body))
            .into_core()
    }
}

trait IntoCore {
    fn into_core(self) -> WebhookVerdict;
}

impl IntoCore for rakazo_adapters::telephony::WebhookVerdict {
    fn into_core(self) -> WebhookVerdict {
        match self {
            rakazo_adapters::telephony::WebhookVerdict::Observation(obs) => {
                use rakazo_adapters::telephony::PhoneCallStatus as S;
                WebhookVerdict::Observation(PhoneCallObservation {
                    external_id: obs.external_id,
                    status: match obs.status {
                        S::Ringing => ObservationStatus::Ringing,
                        S::Answered => ObservationStatus::Answered,
                        S::Completed => ObservationStatus::Completed,
                        S::Busy => ObservationStatus::Busy,
                        S::NoAnswer => ObservationStatus::NoAnswer,
                        S::Failed => ObservationStatus::Failed,
                        S::Canceled => ObservationStatus::Canceled,
                    },
                    duration_seconds: obs.duration_seconds,
                })
            }
            rakazo_adapters::telephony::WebhookVerdict::Ignored => WebhookVerdict::Ignored,
            rakazo_adapters::telephony::WebhookVerdict::Invalid => WebhookVerdict::Invalid,
        }
    }
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn place_observe_end_lifecycle() {
    test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "life").await;
        let emulator = Arc::new(TelephonyEmulator::new());
        let svc = service(&pool, emulator.clone(), None);
        let call_id = place_ok(&svc, &fx, "effect-1").await;
        assert_eq!(call_id, repo::call_id_for("effect-1"));
        // One provider request, canonical stream params.
        {
            let calls = emulator.calls.lock().unwrap();
            assert_eq!(calls.len(), 1);
            let placed = calls.values().next().unwrap();
            assert_eq!(placed.request.to, "+18005550134");
            assert!(placed.request.stream.url.starts_with("wss://example.test/api/phone-calls/media"), "{}", placed.request.stream.url);
            let params: HashMap<_, _> = placed.request.stream.parameters.iter().cloned().collect();
            assert_eq!(params.get("callId").map(String::as_str), Some(call_id.as_str()));
            assert!(params.get("token").is_some_and(|t| !t.is_empty()));
        }
        // Row, card, event, recover job.
        let row = call_row(&pool, &call_id).await;
        assert_eq!(row.status, "dialing");
        assert!(row.external_id.is_some());
        assert_eq!(row.to_number, "+18005550134");
        assert_eq!(row.facts.len(), 1);
        let blocks: Value = sqlx::query_scalar(r#"SELECT blocks FROM messages WHERE "clientNonce" = $1"#)
            .bind(format!("phone-call:{call_id}")).fetch_one(&pool).await.unwrap();
        assert_eq!(blocks[0]["status"], "dialing");
        assert_eq!(blocks[0]["lines"], 0);
        let jobs: i64 = sqlx::query_scalar("SELECT count(*) FROM rakazo_jobs WHERE key = $1")
            .bind(repo::recover_job_key(&call_id)).fetch_one(&pool).await.unwrap();
        assert_eq!(jobs, 1);
        // Same effect again: same call, nothing dialed twice.
        let again = place_ok(&svc, &fx, "effect-1").await;
        assert_eq!(again, call_id);
        assert_eq!(emulator.calls.lock().unwrap().len(), 1);

        // Answered moves dialing -> connected; a late answered
        // after hold never undoes the hold.
        svc.answered(&call_id, &fx.thread, chrono::Utc::now().naive_utc()).await.unwrap();
        assert_eq!(call_row(&pool, &call_id).await.status, "connected");
        svc.set_status(&call_id, &fx.thread, rakazo_core::telephony::CallStatus::OnHold).await.unwrap();
        svc.observe(&PhoneCallObservation {
            external_id: call_row(&pool, &call_id).await.external_id.unwrap(),
            status: ObservationStatus::Answered,
            duration_seconds: None,
        }).await.unwrap();
        assert_eq!(call_row(&pool, &call_id).await.status, "on_hold");

        // Lines, card count, say, transcript access.
        let actor = PhoneCallActor { user_id: fx.user.clone(), space_id: fx.space.clone() };
        svc.add_lines(&call_id, &fx.thread, &[
            PhoneCallLine { speaker: LineSpeaker::Agent, text: "Hello".into(), at_ms: 10 },
            PhoneCallLine { speaker: LineSpeaker::Party, text: "Hi there".into(), at_ms: 20 },
        ], false).await.unwrap();
        svc.say(&actor, &call_id, "Tell them the order number").await.unwrap();
        let (status, lines) = svc.transcript(&actor, &call_id).await.unwrap();
        assert_eq!(status, "on_hold");
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[2].speaker, LineSpeaker::User);
        let stranger = PhoneCallActor { user_id: fx.user2.clone(), space_id: fx.space.clone() };
        assert!(matches!(svc.transcript(&stranger, &call_id).await, Err(PhoneCallError::NotFound)));
        let elsewhere = PhoneCallActor { user_id: fx.user.clone(), space_id: fx.space2.clone() };
        assert!(matches!(svc.transcript(&elsewhere, &call_id).await, Err(PhoneCallError::NotFound)));

        // End from the card: hang-up, reason kept, one wake.
        svc.end(&actor, &call_id).await.unwrap();
        let ended = call_row(&pool, &call_id).await;
        assert_eq!(ended.status, "ended");
        assert_eq!(ended.end_reason.as_deref(), Some("ended_by_user"));
        assert_eq!(wake_count(&pool, &call_id).await, 1);
        let jobs: i64 = sqlx::query_scalar("SELECT count(*) FROM rakazo_jobs WHERE key = $1")
            .bind(repo::recover_job_key(&call_id)).fetch_one(&pool).await.unwrap();
        assert_eq!(jobs, 0, "recover job removed at finish");
        svc.end(&actor, &call_id).await.unwrap();
        assert_eq!(wake_count(&pool, &call_id).await, 1, "end settles once");
        assert!(matches!(svc.say(&actor, &call_id, "late").await, Err(PhoneCallError::ConflictEnded)));
    }).await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn limits_lines_and_refusals() {
    test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "limits").await;
        let emulator = Arc::new(TelephonyEmulator::new());
        let svc = service(&pool, emulator.clone(), None);
        // Ten calls already today: the eleventh is refused
        // before any number is bought.
        for i in 0..10 {
            let id = format!("seeded-call-{i}-{}", nonce());
            sqlx::query(
                r#"INSERT INTO phone_calls (id, "spaceId", "userId", "botId", "threadId", "runId", provider, "toNumber", "toLabel", goal, status, "streamTokenHash", "maxSeconds", "createdAt")
                   VALUES ($1, $2, $3, $4, $5, $6, 'emulator', '+18005550134', 'Seeded', 'seeded', 'ended', 'x', 3600, now())"#,
            )
            .bind(&id).bind(&fx.space).bind(&fx.user).bind(&fx.bot).bind(&fx.thread).bind(&fx.run_id)
            .execute(&pool).await.unwrap();
        }
        match svc.place(&run_for(&fx), &input(), "effect-daily", &write_for(&fx)).await.unwrap() {
            PlaceOutcome::Refused(text) => assert_eq!(text, "You can place at most 10 calls a day."),
            other => panic!("expected refusal, got {other:?}"),
        }
        assert_eq!(emulator.numbers.lock().unwrap().len(), 0, "no number bought");
        assert_eq!(emulator.calls.lock().unwrap().len(), 0);

        // A space the deployment does not offer calls in.
        let fx2 = seed(&pool, "limits2").await;
        let svc2 = service(&pool, emulator.clone(), Some(std::collections::HashSet::new()));
        match svc2.place(&run_for(&fx2), &input(), "effect-space", &write_for(&fx2)).await.unwrap() {
            PlaceOutcome::Refused(text) => assert_eq!(text, "Phone calls are not available here."),
            other => panic!("expected refusal, got {other:?}"),
        }

        // Two first calls share one bought line.
        let fx3 = seed(&pool, "limits3").await;
        let svc3 = service(&pool, emulator.clone(), None);
        let _ = place_ok(&svc3, &fx3, "effect-a").await;
        let _ = place_ok(&svc3, &fx3, "effect-b").await;
        assert_eq!(emulator.numbers.lock().unwrap().len(), 1, "one line remains");
        let lines: i64 = sqlx::query_scalar("SELECT count(*) FROM phone_lines").fetch_one(&pool).await.unwrap();
        assert_eq!(lines, 1);
    }).await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn end_before_provider_id_and_hangup_failure() {
    test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "endearly").await;
        let fake = FakeTelephony::new();
        let svc = service(&pool, fake.clone(), None);
        let actor = PhoneCallActor { user_id: fx.user.clone(), space_id: fx.space.clone() };
        // A dialing call whose provider id was never recorded
        // (inserted directly): end settles it without a hang-up.
        let call_id = repo::call_id_for("effect-early");
        {
            let mut conn = pool.acquire().await.unwrap();
            repo::insert_call(&mut conn, None, &repo::NewPhoneCall {
                id: &call_id,
                space_id: &fx.space,
                user_id: &fx.user,
                bot_id: &fx.bot,
                thread_id: &fx.thread,
                run_id: &fx.run_id,
                line_id: None,
                provider: "fake",
                to_number: "+18005550134",
                to_label: "Acme",
                goal: "g",
                facts: &[],
                language: None,
                stream_token_hash: &repo::hash_token("tok"),
                max_seconds: 3600,
            }).await.unwrap();
        }
        svc.end(&actor, &call_id).await.unwrap();
        let row = call_row(&pool, &call_id).await;
        assert_eq!(row.status, "ended");
        assert_eq!(row.end_reason.as_deref(), Some("ended_by_user"));
        assert!(fake.inner.lock().unwrap().hangups.is_empty());

        // A failed hang-up takes the user's reason back and
        // leaves the call live.
        let call_id2 = place_ok(&svc, &fx, "effect-hangfail").await;
        fake.inner.lock().unwrap().fail_hangup = true;
        let err = svc.end(&actor, &call_id2).await.unwrap_err();
        assert!(matches!(err, PhoneCallError::Provider(_)), "{err:?}");
        let row2 = call_row(&pool, &call_id2).await;
        assert_eq!(row2.status, "dialing");
        assert_eq!(row2.end_reason, None, "reason taken back");
    }).await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn recover_matrix() {
    test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "recover").await;
        let fake = FakeTelephony::new();
        let svc = service(&pool, fake.clone(), None);
        // No row: nothing.
        svc.recover("00000000-0000-4000-8000-000000000000").await.unwrap();

        // Lease alive: requeued, untouched.
        let live = place_ok(&svc, &fx, "effect-live").await;
        sqlx::query(r#"INSERT INTO leases (key, fence, "expiresAt") VALUES ($1, 1, clock_timestamp() + interval '5 minutes')"#)
            .bind(repo::lease_key(&live)).execute(&pool).await.unwrap();
        svc.recover(&live).await.unwrap();
        assert_eq!(call_row(&pool, &live).await.status, "dialing");
        let jobs: i64 = sqlx::query_scalar("SELECT count(*) FROM rakazo_jobs WHERE key = $1")
            .bind(repo::recover_job_key(&live)).fetch_one(&pool).await.unwrap();
        assert_eq!(jobs, 1);
        sqlx::query("DELETE FROM leases WHERE key = $1").bind(repo::lease_key(&live)).execute(&pool).await.unwrap();

        // Provider still ringing: requeued.
        fake.inner.lock().unwrap().get_status = Some(ObservationStatus::Ringing);
        svc.recover(&live).await.unwrap();
        assert_eq!(call_row(&pool, &live).await.status, "dialing");

        // Provider says answered: hand-over redirect under a
        // fresh token.
        let before = call_row(&pool, &live).await.stream_token_hash;
        fake.inner.lock().unwrap().get_status = Some(ObservationStatus::Answered);
        svc.recover(&live).await.unwrap();
        {
            let inner = fake.inner.lock().unwrap();
            assert_eq!(inner.redirects.len(), 1);
            assert_eq!(inner.redirects[0].1.parameters[0].0, "callId");
        }
        assert_ne!(call_row(&pool, &live).await.stream_token_hash, before);

        // Provider says it is over: ends with its reason and
        // duration.
        fake.inner.lock().unwrap().get_status = Some(ObservationStatus::Busy);
        svc.recover(&live).await.unwrap();
        let row = call_row(&pool, &live).await;
        assert_eq!(row.status, "ended");
        assert_eq!(row.end_reason.as_deref(), Some("busy"));
        // Ended: nothing more happens.
        svc.recover(&live).await.unwrap();
        assert_eq!(wake_count(&pool, &live).await, 1);

        // No provider id: failed. Provider knows nothing:
        // completed. User-ended: hang-up finished here.
        let noext = place_ok(&svc, &fx, "effect-noext").await;
        sqlx::query(r#"UPDATE phone_calls SET "externalId" = NULL WHERE id = $1"#).bind(&noext).execute(&pool).await.unwrap();
        svc.recover(&noext).await.unwrap();
        assert_eq!(call_row(&pool, &noext).await.end_reason.as_deref(), Some("failed"));

        let gone = place_ok(&svc, &fx, "effect-gone").await;
        fake.inner.lock().unwrap().get_status = None;
        svc.recover(&gone).await.unwrap();
        assert_eq!(call_row(&pool, &gone).await.end_reason.as_deref(), Some("completed"));

        let by_user = place_ok(&svc, &fx, "effect-byuser").await;
        let by_user_external = call_row(&pool, &by_user).await.external_id.unwrap();
        sqlx::query(r#"UPDATE phone_calls SET "endReason" = 'ended_by_user' WHERE id = $1"#)
            .bind(&by_user).execute(&pool).await.unwrap();
        svc.recover(&by_user).await.unwrap();
        assert_eq!(call_row(&pool, &by_user).await.end_reason.as_deref(), Some("ended_by_user"));
        assert!(fake.inner.lock().unwrap().hangups.iter().any(|id| id == &by_user_external));
    }).await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn transcript_caps_finish_once_and_paused() {
    test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "caps").await;
        let fake = FakeTelephony::new();
        let svc = service(&pool, fake.clone(), None);
        let call_id = place_ok(&svc, &fx, "effect-caps").await;
        // 600 cap with 50 reserved for the user's lines.
        let batch: Vec<PhoneCallLine> = (0..600)
            .map(|i| PhoneCallLine { speaker: LineSpeaker::Party, text: format!("line {i}"), at_ms: i })
            .collect();
        let added = svc.add_lines(&call_id, &fx.thread, &batch, false).await.unwrap();
        assert_eq!(added, 550);
        let actor = PhoneCallActor { user_id: fx.user.clone(), space_id: fx.space.clone() };
        svc.say(&actor, &call_id, "still there?").await.unwrap();
        let (_, lines) = svc.transcript(&actor, &call_id).await.unwrap();
        assert_eq!(lines.len(), 551);
        let added2 = svc.add_lines(&call_id, &fx.thread, &[PhoneCallLine {
            speaker: LineSpeaker::Party, text: "dropped".into(), at_ms: 601,
        }], false).await.unwrap();
        assert_eq!(added2, 0);

        // End settles once however it arrives.
        let external = call_row(&pool, &call_id).await.external_id.unwrap();
        svc.observe(&PhoneCallObservation {
            external_id: external.clone(),
            status: ObservationStatus::Completed,
            duration_seconds: Some(30),
        }).await.unwrap();
        svc.observe(&PhoneCallObservation {
            external_id: external,
            status: ObservationStatus::Completed,
            duration_seconds: Some(30),
        }).await.unwrap();
        svc.recover(&call_id).await.unwrap();
        assert_eq!(wake_count(&pool, &call_id).await, 1);
        let row = call_row(&pool, &call_id).await;
        assert_eq!(row.status, "ended");

        // In a paused space the call still ends (row, card,
        // job gone) but no task or run is created (H16).
        let fx2 = seed(&pool, "paused").await;
        let call2 = place_ok(&svc, &fx2, "effect-paused").await;
        sqlx::query(r#"UPDATE spaces SET "pausedAt" = now() WHERE id = $1"#)
            .bind(&fx2.space).execute(&pool).await.unwrap();
        let external2 = call_row(&pool, &call2).await.external_id.unwrap();
        svc.observe(&PhoneCallObservation {
            external_id: external2,
            status: ObservationStatus::Completed,
            duration_seconds: Some(5),
        }).await.unwrap();
        let row2 = call_row(&pool, &call2).await;
        assert_eq!(row2.status, "ended", "paused space still ends the call");
        assert_eq!(wake_count(&pool, &call2).await, 0, "no wake run while paused");
        let tasks: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM tasks WHERE "threadId" = $1 AND prompt LIKE 'Your phone call%'"#,
        ).bind(&fx2.thread).fetch_one(&pool).await.unwrap();
        assert_eq!(tasks, 0);
        let jobs: i64 = sqlx::query_scalar("SELECT count(*) FROM rakazo_jobs WHERE key = $1")
            .bind(repo::recover_job_key(&call2)).fetch_one(&pool).await.unwrap();
        assert_eq!(jobs, 0);
        let blocks: Value = sqlx::query_scalar(r#"SELECT blocks FROM messages WHERE "clientNonce" = $1"#)
            .bind(format!("phone-call:{call2}")).fetch_one(&pool).await.unwrap();
        assert_eq!(blocks[0]["status"], "ended");
    }).await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn sealed_columns_round_trip() {
    test_url();
    // SAFETY: this test owns the process env (serial suite).
    unsafe {
        std::env::set_var("ENCRYPTION_KEY", "test-encryption-key-phone-tests");
        std::env::set_var("BETTER_AUTH_SECRET", "test-secret-for-pg-tests-only-0123456789");
    }
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "sealed").await;
        let ring = Arc::new(ContentKeyRing::from_process_env().expect("ring from env"));
        rakazo_db::space_keys::ensure_current_key(&pool, &ring, &fx.space).await.unwrap();
        let emulator = Arc::new(TelephonyEmulator::new());
        let svc = PhoneCallService::new(
            pool.clone(),
            Some(ring.clone()),
            Arc::new(PgJobQueue::new(pool.clone())),
            emulator,
            "https://example.test".to_owned(),
            TelephonyLimits { max_numbers: 50, daily_calls: 10, max_call_minutes: 60 },
            None,
        );
        svc.set_bridge_ready(true);
        let call_id = place_ok(&svc, &fx, "effect-sealed").await;
        let stored: String = sqlx::query_scalar(r#"SELECT "toNumber" FROM phone_calls WHERE id = $1"#)
            .bind(&call_id).fetch_one(&pool).await.unwrap();
        assert_ne!(stored, "+18005550134", "toNumber sealed at rest");
        assert!(rakazo_auth::content_crypto::is_ciphertext(&stored));
        let row = {
            let mut conn = pool.acquire().await.unwrap();
            repo::find_by_id(&mut conn, Some(&ring), &call_id).await.unwrap().unwrap()
        };
        assert_eq!(row.to_number, "+18005550134");
        assert_eq!(row.to_label, "Acme Bank support");
        assert_eq!(row.facts[0].label, "Account holder");
    }).await;
}

fn actor_ctx(user: &str, space: &str) -> ActorContext {
    ActorContext {
        actor: Actor {
            user_id: rakazo_contracts::ids::Id::new(user.to_owned()).unwrap(),
            space_id: rakazo_contracts::ids::Id::new(space.to_owned()).unwrap(),
            email: format!("{user}@example.test"),
            is_deployment_owner: false,
        },
        session_id: Some("session_1".into()),
        space_paused: Some(false),
        user_labs: vec![],
        browser_session_cookie: None,
        native_session_id: None,
    }
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn webhooks_and_procedures() {
    test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "wire").await;
        let emulator = Arc::new(TelephonyEmulator::new());
        let svc = service(&pool, emulator.clone(), None);
        let call_id = place_ok(&svc, &fx, "effect-wire").await;
        let state = rakazo_api::phone_call_http::PhoneCallPgState::with_service(svc.clone());
        // Webhooks against the emulator (unsigned accepted).
        let http = rakazo_api::phone_call_http::mounted(state.clone());
        let external = call_row(&pool, &call_id).await.external_id.unwrap();
        let body = format!("CallSid={external}&CallStatus=in-progress&CallDuration=12");
        let resp = http.clone().oneshot(
            Request::builder().method("POST").uri("/api/phone-calls/events")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(body)).unwrap(),
        ).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
        assert_eq!(call_row(&pool, &call_id).await.status, "connected");
        // Repeated callback is harmless; unknown call ignored.
        let resp = http.clone().oneshot(
            Request::builder().method("POST").uri("/api/phone-calls/events")
                .body(Body::from(format!("CallSid={external}&CallStatus=completed&CallDuration=70"))).unwrap(),
        ).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
        assert_eq!(call_row(&pool, &call_id).await.status, "ended");
        let resp = http.clone().oneshot(
            Request::builder().method("POST").uri("/api/phone-calls/events")
                .body(Body::from("CallSid=CA-foreign&CallStatus=completed")).unwrap(),
        ).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
        // Oversized body: 413.
        let big = "x".repeat(64 * 1024 + 1);
        let resp = http.clone().oneshot(
            Request::builder().method("POST").uri("/api/phone-calls/events")
                .body(Body::from(big)).unwrap(),
        ).await.unwrap();
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
        // Inbound: the spoken line answers.
        let resp = http.clone().oneshot(
            Request::builder().method("POST").uri("/api/phone-calls/inbound")
                .body(Body::from("CallSid=CA-whatever")).unwrap(),
        ).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // Twilio signatures: wrong is 401, right is accepted,
        // over our own address (H25).
        let twilio = Arc::new(TwilioTelephonyProvider::new(TwilioConfig {
            account_id: "ACtest".to_owned(),
            api_key: "SKtest".to_owned(),
            api_secret: "secret".to_owned(),
            webhook_secret: "whsec".to_owned(),
        }));
        let svc2 = service(&pool, twilio, None);
        let http2 = rakazo_api::phone_call_http::mounted(
            rakazo_api::phone_call_http::PhoneCallPgState::with_service(svc2.clone()),
        );
        let form = "CallSid=CA0123456789abcdef0123456789abcdef&CallStatus=completed";
        let resp = http2.clone().oneshot(
            Request::builder().method("POST").uri("/api/phone-calls/events")
                .header("x-twilio-signature", "bogus")
                .body(Body::from(form.to_owned())).unwrap(),
        ).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        let params = rakazo_adapters::telephony::parse_form_body(form);
        let good = rakazo_adapters::telephony::twilio_signature(
            "whsec",
            &svc2.status_url(),
            &params,
        );
        let resp = http2.clone().oneshot(
            Request::builder().method("POST").uri("/api/phone-calls/events")
                .header("x-twilio-signature", good)
                .body(Body::from(form.to_owned())).unwrap(),
        ).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);

        // Procedures with a signed-in actor.
        let rpc_with = |user: String, space: String| {
            let ctx = actor_ctx(&user, &space);
            rakazo_api::rpc_phone_calls_pg::router(state.clone())
                .layer(axum::Extension(ctx))
        };
        let owner_app = rpc_with(fx.user.clone(), fx.space.clone());
        let resp = owner_app.clone().oneshot(
            Request::builder().method("POST").uri("/rpc/phoneCalls/transcript")
                .header("content-type", "application/json")
                .body(Body::from(json!({ "json": { "callId": call_id } }).to_string())).unwrap(),
        ).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let resp = owner_app.clone().oneshot(
            Request::builder().method("POST").uri("/rpc/phoneCalls/say")
                .body(Body::from(json!({ "json": { "callId": call_id, "text": "hi" } }).to_string())).unwrap(),
        ).await.unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT, "ended call say conflicts");
        let stranger_app = rpc_with(fx.user2.clone(), fx.space.clone());
        let resp = stranger_app.oneshot(
            Request::builder().method("POST").uri("/rpc/phoneCalls/transcript")
                .body(Body::from(json!({ "json": { "callId": call_id } }).to_string())).unwrap(),
        ).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        // No telephony: 404 unavailable (H27).
        let bare = rakazo_api::rpc_phone_calls_pg::router(
            rakazo_api::phone_call_http::PhoneCallPgState { service: None, bridge: None },
        ).layer(axum::Extension(actor_ctx(&fx.user, &fx.space)));
        let resp = bare.oneshot(
            Request::builder().method("POST").uri("/rpc/phoneCalls/transcript")
                .body(Body::from(json!({ "json": { "callId": call_id } }).to_string())).unwrap(),
        ).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }).await;
}
