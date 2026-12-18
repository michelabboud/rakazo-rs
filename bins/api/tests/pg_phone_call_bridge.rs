#![allow(dead_code, clippy::too_many_arguments)]

//! MTG-17 gated PG acceptance: the media socket gates, the
//! conversation both ways, tools, hold, questions and user
//! lines, hand-over resume, deletion during a call, the
//! time warning, and live-client failures. A fake realtime
//! session stands in for the voice provider; the emulator
//! stands in for the phone network. Cases mirror
//! `phone-call-bridge.test.ts` (B1-B17).

use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::{Mutex, mpsc};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::Request as HttpRequest;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, Message};

use rakazo_adapters::telephony::TelephonyEmulator;
use rakazo_core::realtime_voice::{
    RealtimeSessionRequest, RealtimeVoiceEvent, RealtimeVoiceSession, SessionEvents,
    SessionFuture,
};
use rakazo_core::telephony::{
    LineSpeaker, TelephonyLimits,
};
use rakazo_db::phone_call_service::{PhoneCallService, PlaceCallRun, PlaceOutcome};
use rakazo_db::phone_calls as repo;
use rakazo_db::queue::PgJobQueue;
use rakazo_db::run_history::RunWrite;
use rakazo_api::phone_call_bridge::{PhoneCallBridge, PhoneCallOwner, SessionFactory};
use rakazo_api::phone_call_http::PhoneCallPgState;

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
        space: format!("space_{tag}_{run}"),
        bot: format!("bot_{tag}_{run}"),
        thread: format!("thread_{tag}_{run}"),
        task: format!("task_{tag}_{run}"),
        run_id: format!("run_{tag}_{run}"),
    };
    sqlx::query(r#"INSERT INTO "organization" (id, slug, name, "createdAt") VALUES ($1, $1, $1, now())"#)
        .bind(&fx.org).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO "user" (id, email, name, "createdAt", "updatedAt") VALUES ($1, $2, 'Sam Example', now(), now())"#)
        .bind(&fx.user).bind(format!("{}@example.test", fx.user)).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO "member" (id, "organizationId", "userId", role, "createdAt") VALUES ($1, $2, $3, 'owner', now())"#)
        .bind(format!("member_{}", fx.user)).bind(&fx.org).bind(&fx.user).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO spaces (id, "organizationId", name) VALUES ($1, $2, 'S')"#)
        .bind(&fx.space).bind(&fx.org).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", "createdAt") VALUES ($1, $2, $3, $4, now())"#)
        .bind(format!("sm_{}", fx.user)).bind(&fx.space).bind(&fx.org).bind(&fx.user).execute(pool).await.unwrap();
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

#[derive(Default, Debug)]
struct FakeRecord {
    owner_user: String,
    instructions: String,
    language: Option<String>,
    tools: Vec<String>,
    appended: Vec<String>,
    instructed: Vec<String>,
    tool_results: Vec<(String, String, bool)>,
    closed: bool,
}

struct FakeHandle {
    record: Arc<Mutex<FakeRecord>>,
    events: mpsc::UnboundedSender<RealtimeVoiceEvent>,
}

struct FakeSession {
    record: Arc<Mutex<FakeRecord>>,
}

impl RealtimeVoiceSession for FakeSession {
    fn append_audio(&self, payload: &str) {
        let record = Arc::clone(&self.record);
        let payload = payload.to_owned();
        tokio::spawn(async move { record.lock().await.appended.push(payload) });
    }
    fn instruct(&self, text: &str) {
        let record = Arc::clone(&self.record);
        let text = text.to_owned();
        tokio::spawn(async move { record.lock().await.instructed.push(text) });
    }
    fn tool_result(&self, call_id: &str, output: &str, respond: bool) {
        let record = Arc::clone(&self.record);
        let entry = (call_id.to_owned(), output.to_owned(), respond);
        tokio::spawn(async move { record.lock().await.tool_results.push(entry) });
    }
    fn close(&self) -> SessionFuture<'_, ()> {
        let record = Arc::clone(&self.record);
        Box::pin(async move {
            record.lock().await.closed = true;
        })
    }
}

type Registry = Arc<Mutex<Vec<FakeHandle>>>;

fn fake_factory(registry: Registry, fail: bool) -> SessionFactory {
    Arc::new(move |owner: PhoneCallOwner, request: RealtimeSessionRequest, events: SessionEvents| {
        let registry = Arc::clone(&registry);
        Box::pin(async move {
            if fail {
                return Err("no voice".to_owned());
            }
            let record = Arc::new(Mutex::new(FakeRecord {
                owner_user: owner.user_id.clone(),
                instructions: request.instructions.clone(),
                language: request.language.clone(),
                tools: request.tools.iter().map(|t| t.name.clone()).collect(),
                ..FakeRecord::default()
            }));
            registry.lock().await.push(FakeHandle {
                record: Arc::clone(&record),
                events,
            });
            Ok(Arc::new(FakeSession { record }) as Arc<dyn RealtimeVoiceSession>)
        })
    })
}

async fn wait_session(registry: &Registry, index: usize) -> FakeHandle {
    for _ in 0..200 {
        let list = registry.lock().await;
        if list.len() > index {
            let handle = &list[index];
            return FakeHandle {
                record: Arc::clone(&handle.record),
                events: handle.events.clone(),
            };
        }
        drop(list);
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("session {index} never opened");
}

async fn wait_record<F: Fn(&FakeRecord) -> bool>(handle: &FakeHandle, what: &str, check: F) {
    for _ in 0..240 {
        let record = handle.record.lock().await;
        if check(&record) {
            return;
        }
        drop(record);
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("timed out waiting for {what}");
}

fn rig(pool: &PgPool, emulator: Arc<TelephonyEmulator>, factory: SessionFactory) -> (Arc<PhoneCallService>, Arc<PhoneCallBridge>, String) {
    let svc = PhoneCallService::new(
        pool.clone(),
        None,
        Arc::new(PgJobQueue::new(pool.clone())),
        emulator,
        "https://example.test".to_owned(),
        TelephonyLimits { max_numbers: 50, daily_calls: 10, max_call_minutes: 60 },
        None,
    );
    svc.set_bridge_ready(true);
    let svc = Arc::new(svc);
    let queue = Arc::new(PgJobQueue::new(pool.clone()));
    let bridge = PhoneCallBridge::new(Arc::clone(&svc), pool.clone(), queue, factory);
    (svc, bridge, String::new())
}

async fn serve(state: PhoneCallPgState) -> String {
    let app = rakazo_api::phone_call_http::mounted(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("ws://{addr}/api/phone-calls/media")
}

/// Places a real call through the service, then swaps its
/// token for a known one the test can present.
async fn place_with_token(pool: &PgPool, svc: &PhoneCallService, fx: &Fx, effect: &str) -> String {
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
    let input = rakazo_db::phone_call_service::canonical_place_call(&json!({
        "to": "+18005550134", "name": "Acme Bank support", "goal": "Ask why the card was charged twice",
        "facts": [{ "label": "Order", "value": "42" }],
    }))
    .unwrap();
    let call_id = match svc.place(&run, &input, effect, &write).await.unwrap() {
        PlaceOutcome::Placed { call_id, .. } => call_id,
        other => panic!("{other:?}"),
    };
    sqlx::query(r#"UPDATE phone_calls SET "streamTokenHash" = $2 WHERE id = $1"#)
        .bind(&call_id)
        .bind(repo::hash_token("test-token"))
        .execute(pool)
        .await
        .unwrap();
    call_id
}

async fn call_row(pool: &PgPool, id: &str) -> repo::PhoneCallRow {
    let mut conn = pool.acquire().await.unwrap();
    repo::find_by_id(&mut conn, None, id).await.unwrap().expect("call row")
}

fn start_frame(call_id: &str, token: &str, external: &str) -> String {
    json!({
        "event": "start",
        "streamSid": "MZ-test-1",
        "start": {
            "streamSid": "MZ-test-1",
            "callSid": external,
            "customParameters": { "callId": call_id, "token": token },
        },
    })
    .to_string()
}

fn media_frame(payload: &str) -> String {
    json!({ "event": "media", "streamSid": "MZ-test-1", "media": { "track": "inbound", "payload": payload } }).to_string()
}

async fn connect(url: &str) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>> {
    let mut request: HttpRequest<()> = url.into_client_request().unwrap();
    request.headers_mut().insert(
        tokio_tungstenite::tungstenite::http::HeaderName::from_static("authorization"),
        "Bearer x".parse().unwrap(),
    );
    let (ws, _) = tokio_tungstenite::connect_async(request).await.unwrap();
    ws
}

async fn recv_json(
    ws: &mut tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    what: &str,
) -> Value {
    for _ in 0..40 {
        match tokio::time::timeout(Duration::from_millis(250), ws.next()).await {
            Ok(Some(Ok(Message::Text(text)))) => {
                if let Ok(value) = serde_json::from_str::<Value>(&text) {
                    return value;
                }
            }
            Ok(Some(Ok(Message::Close(_)))) => panic!("closed while waiting for {what}"),
            Ok(Some(Err(_))) => continue,
            Ok(Some(Ok(_))) => continue,
            Ok(None) => panic!("ended while waiting for {what}"),
            Err(_) => continue,
        }
    }
    panic!("timed out waiting for {what}");
}

async fn expect_no_frame(
    ws: &mut tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    millis: u64,
) {
    match tokio::time::timeout(Duration::from_millis(millis), ws.next()).await {
        Err(_) => {}
        Ok(frame) => panic!("unexpected frame: {frame:?}"),
    }
}

async fn close_code(
    ws: &mut tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
) -> Option<u16> {
    for _ in 0..40 {
        match tokio::time::timeout(Duration::from_millis(250), ws.next()).await {
            Ok(Some(Ok(Message::Close(frame)))) => return frame.map(|f: CloseFrame| f.code.into()),
            Ok(Some(Ok(_))) => continue,
            Ok(None) => return None,
            Ok(Some(Err(_))) => return None,
            Err(_) => continue,
        }
    }
    panic!("no close frame arrived");
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn gates_and_conversation() {
    test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "bridge1").await;
        let emulator = Arc::new(TelephonyEmulator::new());
        let registry: Registry = Arc::new(Mutex::new(Vec::new()));
        let (svc, bridge, _) = rig(&pool, emulator.clone(), fake_factory(registry.clone(), false));
        let call_id = place_with_token(&pool, &svc, &fx, "effect-bridge-1").await;
        let external = call_row(&pool, &call_id).await.external_id.unwrap();
        let state = PhoneCallPgState::with_bridge(svc.clone(), bridge.clone());
        let url = serve(state).await;

        // Wrong token: refused at 1008 before anything opens.
        let mut ws = connect(&url).await;
        ws.send(Message::Text(start_frame(&call_id, "wrong", &external).into())).await.unwrap();
        assert_eq!(close_code(&mut ws).await, Some(1008));
        assert_eq!(registry.lock().await.len(), 0, "no session before the token check");

        // Unknown call id (well-formed): refused.
        let mut ws = connect(&url).await;
        ws.send(Message::Text(start_frame("00000000-0000-4000-8000-000000000000", "test-token", &external).into()))
            .await
            .unwrap();
        assert_eq!(close_code(&mut ws).await, Some(1008));
        assert_eq!(registry.lock().await.len(), 0);

        // Garbage before start is ignored; the real start works.
        let mut ws = connect(&url).await;
        ws.send(Message::Text("not json".into())).await.unwrap();
        ws.send(Message::Text(start_frame(&call_id, "test-token", &external).into())).await.unwrap();
        let handle = wait_session(&registry, 0).await;
        {
            let record = handle.record.lock().await;
            assert_eq!(record.owner_user, fx.user);
            assert!(record.instructions.contains("Ask why the card was charged twice"));
            assert!(record.instructions.contains("- Order: 42"));
            assert_eq!(record.tools.len(), 5);
        }
        assert_eq!(call_row(&pool, &call_id).await.status, "connected");

        // Far-end audio reaches the agent; agent audio and
        // barge-in clear reach the line.
        ws.send(Message::Text(media_frame("QUJD").into())).await.unwrap();
        wait_record(&handle, "forwarded audio", |r| r.appended.contains(&"QUJD".to_owned())).await;
        handle.events.send(RealtimeVoiceEvent::Audio { payload: "REVG".into() }).unwrap();
        let frame = recv_json(&mut ws, "agent audio").await;
        assert_eq!(frame["event"], "media");
        assert_eq!(frame["media"]["payload"], "REVG");
        handle.events.send(RealtimeVoiceEvent::SpeechStarted).unwrap();
        let frame = recv_json(&mut ws, "clear").await;
        assert_eq!(frame["event"], "clear");

        // Transcripts land on the row.
        handle.events.send(RealtimeVoiceEvent::Transcript { speaker: LineSpeaker::Party, text: "Hello there".into() }).unwrap();
        handle.events.send(RealtimeVoiceEvent::Transcript { speaker: LineSpeaker::Agent, text: "Hi, calling for Sam".into() }).unwrap();
        for _ in 0..100 {
            if call_row(&pool, &call_id).await.transcript.len() >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let lines = call_row(&pool, &call_id).await.transcript;
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert_eq!(lines[0].speaker, LineSpeaker::Party);

        // press_keys: valid presses, notes, replies.
        handle.events.send(RealtimeVoiceEvent::ToolCall {
            call_id: "tc1".into(), name: "press_keys".into(), arguments: "{\"digits\":\"1 2\"}".into(),
        }).unwrap();
        let frame = recv_json(&mut ws, "dtmf").await;
        assert_eq!(frame["event"], "dtmf");
        assert_eq!(frame["dtmf"]["digits"], "12");
        wait_record(&handle, "pressed reply", |r| {
            r.tool_results.iter().any(|(_, out, respond)| out == "Pressed." && !*respond)
        }).await;
        handle.events.send(RealtimeVoiceEvent::ToolCall {
            call_id: "tc2".into(), name: "press_keys".into(), arguments: "{\"digits\":\"12a\"}".into(),
        }).unwrap();
        wait_record(&handle, "bad keys reply", |r| {
            r.tool_results.iter().any(|(_, out, respond)| out.contains("Only 0-9") && *respond)
        }).await;
        // Unknown tool answered too.
        handle.events.send(RealtimeVoiceEvent::ToolCall {
            call_id: "tc3".into(), name: "dance".into(), arguments: "{}".into(),
        }).unwrap();
        wait_record(&handle, "unknown reply", |r| {
            r.tool_results.iter().any(|(_, out, _)| out == "Unknown tool dance.")
        }).await;

        // Hold: row moves, audio withheld, transcript dropped.
        handle.events.send(RealtimeVoiceEvent::ToolCall {
            call_id: "tc4".into(), name: "wait_on_hold".into(), arguments: "{}".into(),
        }).unwrap();
        let frame = recv_json(&mut ws, "hold clear").await;
        assert_eq!(frame["event"], "clear");
        for _ in 0..100 {
            if call_row(&pool, &call_id).await.status == "on_hold" { break; }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(call_row(&pool, &call_id).await.status, "on_hold");
        handle.events.send(RealtimeVoiceEvent::Audio { payload: "R0hJ".into() }).unwrap();
        handle.events.send(RealtimeVoiceEvent::Transcript { speaker: LineSpeaker::Party, text: "hold noise".into() }).unwrap();
        expect_no_frame(&mut ws, 400).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(call_row(&pool, &call_id).await.transcript.iter().filter(|l| l.text == "hold noise").count(), 0);

        // Person answered: heard again.
        handle.events.send(RealtimeVoiceEvent::ToolCall {
            call_id: "tc5".into(), name: "person_answered".into(), arguments: "{}".into(),
        }).unwrap();
        wait_record(&handle, "answered reply", |r| {
            r.tool_results.iter().any(|(_, out, respond)| out.contains("can be heard again") && *respond)
        }).await;
        for _ in 0..100 {
            if call_row(&pool, &call_id).await.status == "connected" { break; }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(call_row(&pool, &call_id).await.status, "connected");

        // ask_user puts the question on the card; the owner's
        // say() answers it into the agent and clears it.
        handle.events.send(RealtimeVoiceEvent::ToolCall {
            call_id: "tc6".into(), name: "ask_user".into(),
            arguments: "{\"question\":\"What is the order number?\"}".into(),
        }).unwrap();
        wait_record(&handle, "asked reply", |r| {
            r.tool_results.iter().any(|(_, out, _)| out.starts_with("Asked."))
        }).await;
        async fn card_question(pool: &PgPool, call_id: &str) -> Option<String> {
            let blocks: Value = sqlx::query_scalar(r#"SELECT blocks FROM messages WHERE "clientNonce" = $1"#)
                .bind(format!("phone-call:{call_id}")).fetch_one(pool).await.unwrap();
            blocks[0]["question"].as_str().map(str::to_owned)
        }
        for _ in 0..100 {
            if card_question(&pool, &call_id).await.is_some() { break; }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(card_question(&pool, &call_id).await.as_deref(), Some("What is the order number?"));
        let actor = rakazo_db::phone_call_service::PhoneCallActor { user_id: fx.user.clone(), space_id: fx.space.clone() };
        svc.say(&actor, &call_id, "The order number is 42").await.unwrap();
        wait_record(&handle, "user line instructed", |r| {
            r.instructed.iter().any(|t| t == "From Sam Example: The order number is 42")
        }).await;
        for _ in 0..100 {
            if card_question(&pool, &call_id).await.is_none() { break; }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(card_question(&pool, &call_id).await, None, "question cleared on delivery");

        // end_call: outcome saved first, goodbye, hang up,
        // finish once with one wake.
        handle.events.send(RealtimeVoiceEvent::ToolCall {
            call_id: "tc7".into(), name: "end_call".into(),
            arguments: "{\"outcome\":\"Refund agreed, ref R-9\"}".into(),
        }).unwrap();
        wait_record(&handle, "hanging up reply", |r| {
            r.tool_results.iter().any(|(_, out, _)| out == "Hanging up.")
        }).await;
        for _ in 0..240 {
            if call_row(&pool, &call_id).await.status == "ended" { break; }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let row = call_row(&pool, &call_id).await;
        assert_eq!(row.status, "ended");
        assert_eq!(row.end_reason.as_deref(), Some("completed"));
        assert_eq!(row.outcome.as_deref(), Some("Refund agreed, ref R-9"));
        let wakes: i64 = sqlx::query_scalar(r#"SELECT count(*) FROM runs WHERE trigger = 'phone_call' AND "clientNonce" = $1"#)
            .bind(format!("phone-call-wake:{call_id}")).fetch_one(&pool).await.unwrap();
        assert_eq!(wakes, 1);
        assert_eq!(close_code(&mut ws).await, Some(1000));
        wait_record(&handle, "session closed", |r| r.closed).await;
    }).await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn ended_call_and_factory_failure() {
    test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "bridge2").await;
        let emulator = Arc::new(TelephonyEmulator::new());
        let registry: Registry = Arc::new(Mutex::new(Vec::new()));
        let (svc, bridge, _) = rig(&pool, emulator.clone(), fake_factory(registry.clone(), false));
        let call_id = place_with_token(&pool, &svc, &fx, "effect-ended").await;
        let external = call_row(&pool, &call_id).await.external_id.unwrap();
        let actor = rakazo_db::phone_call_service::PhoneCallActor { user_id: fx.user.clone(), space_id: fx.space.clone() };
        svc.end(&actor, &call_id).await.unwrap();
        let state = PhoneCallPgState::with_bridge(svc.clone(), bridge.clone());
        let url = serve(state).await;
        let mut ws = connect(&url).await;
        ws.send(Message::Text(start_frame(&call_id, "test-token", &external).into())).await.unwrap();
        assert_eq!(close_code(&mut ws).await, Some(1000), "ended call closes normally");
        assert_eq!(registry.lock().await.len(), 0, "no session for an ended call");

        // A session that cannot open ends the call as failed
        // with the unavailable outcome, never silently.
        let fx2 = seed(&pool, "bridge3").await;
        let registry2: Registry = Arc::new(Mutex::new(Vec::new()));
        let (svc2, bridge2, _) = rig(&pool, emulator.clone(), fake_factory(registry2.clone(), true));
        let call2 = place_with_token(&pool, &svc2, &fx2, "effect-novoice").await;
        let external2 = call_row(&pool, &call2).await.external_id.unwrap();
        let url2 = serve(PhoneCallPgState::with_bridge(svc2.clone(), bridge2.clone())).await;
        let mut ws = connect(&url2).await;
        ws.send(Message::Text(start_frame(&call2, "test-token", &external2).into())).await.unwrap();
        for _ in 0..200 {
            if call_row(&pool, &call2).await.status == "ended" { break; }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let row = call_row(&pool, &call2).await;
        assert_eq!(row.status, "ended");
        assert_eq!(row.end_reason.as_deref(), Some("failed"));
        assert_eq!(row.outcome.as_deref(), Some("The call could not start because the voice connection was unavailable."));
        let _ = close_code(&mut ws).await;
    }).await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn drain_hands_over_and_resumes() {
    test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "bridge4").await;
        let emulator = Arc::new(TelephonyEmulator::new());
        let registry: Registry = Arc::new(Mutex::new(Vec::new()));
        let (svc, bridge, _) = rig(&pool, emulator.clone(), fake_factory(registry.clone(), false));
        let call_id = place_with_token(&pool, &svc, &fx, "effect-drain").await;
        let external = call_row(&pool, &call_id).await.external_id.unwrap();
        let before_hash = call_row(&pool, &call_id).await.stream_token_hash;
        let state = PhoneCallPgState::with_bridge(svc.clone(), bridge.clone());
        let url = serve(state).await;
        let mut ws = connect(&url).await;
        ws.send(Message::Text(start_frame(&call_id, "test-token", &external).into())).await.unwrap();
        let handle = wait_session(&registry, 0).await;
        handle.events.send(RealtimeVoiceEvent::Transcript { speaker: LineSpeaker::Agent, text: "We were discussing the refund".into() }).unwrap();
        for _ in 0..100 {
            if !call_row(&pool, &call_id).await.transcript.is_empty() { break; }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        bridge.drain().await;
        wait_record(&handle, "old session closed", |r| r.closed).await;
        // Redirected under a fresh token; the call lives on.
        let row = call_row(&pool, &call_id).await;
        assert_ne!(row.status, "ended");
        assert_ne!(row.stream_token_hash, before_hash, "token rotated");
        let redirects = emulator.calls.lock().unwrap()[&external].redirects.clone();
        assert_eq!(redirects.len(), 1);
        let new_token = redirects[0].parameters.iter().find(|(k, _)| k == "token").map(|(_, v)| v.clone()).expect("redirect token");
        assert_eq!(repo::hash_token(&new_token), row.stream_token_hash);

        // Resume on a fresh socket with the new token, in a
        // second process's bridge: the agent is told the
        // call is under way, not greeted.
        let registry2: Registry = Arc::new(Mutex::new(Vec::new()));
        let (_, bridge2, _) = rig(&pool, emulator.clone(), fake_factory(registry2.clone(), false));
        let url2 = serve(PhoneCallPgState::with_bridge(svc.clone(), bridge2)).await;
        let mut ws2 = connect(&url2).await;
        ws2.send(Message::Text(start_frame(&call_id, &new_token, &external).into())).await.unwrap();
        let handle2 = wait_session(&registry2, 0).await;
        {
            let record = handle2.record.lock().await;
            assert!(record.instructions.contains("already under way"), "{}", record.instructions);
            assert!(record.instructions.contains("We were discussing the refund"));
        }
        // Client hangs up: session closes, call not ended.
        drop(ws2);
        wait_record(&handle2, "resumed session closed", |r| r.closed).await;
        assert_ne!(call_row(&pool, &call_id).await.status, "ended");
        let wakes: i64 = sqlx::query_scalar(r#"SELECT count(*) FROM runs WHERE trigger = 'phone_call' AND "clientNonce" = $1"#)
            .bind(format!("phone-call-wake:{call_id}")).fetch_one(&pool).await.unwrap();
        assert_eq!(wakes, 0);
    }).await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn deletion_and_session_failure_stop_the_carry() {
    test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "bridge5").await;
        let emulator = Arc::new(TelephonyEmulator::new());
        let registry: Registry = Arc::new(Mutex::new(Vec::new()));
        let (svc, bridge, _) = rig(&pool, emulator.clone(), fake_factory(registry.clone(), false));
        let call_id = place_with_token(&pool, &svc, &fx, "effect-deleted").await;
        let external = call_row(&pool, &call_id).await.external_id.unwrap();
        let url = serve(PhoneCallPgState::with_bridge(svc.clone(), bridge.clone())).await;
        let mut ws = connect(&url).await;
        ws.send(Message::Text(start_frame(&call_id, "test-token", &external).into())).await.unwrap();
        let handle = wait_session(&registry, 0).await;
        // The call is deleted with its space: the next lease
        // renewal notices, hangs up, and stops.
        sqlx::query("DELETE FROM phone_calls WHERE id = $1").bind(&call_id).execute(&pool).await.unwrap();
        wait_record(&handle, "carry stops after deletion", |r| r.closed).await;
        let status = emulator.calls.lock().unwrap()[&external].status;
        assert_eq!(format!("{status:?}"), "Completed", "removed call hung up");

        // A live session error stops the carry without ending
        // the call here: the provider callback settles it.
        let fx2 = seed(&pool, "bridge6").await;
        let call2 = place_with_token(&pool, &svc, &fx2, "effect-sessfail").await;
        let external2 = call_row(&pool, &call2).await.external_id.unwrap();
        let mut ws2 = connect(&url).await;
        ws2.send(Message::Text(start_frame(&call2, "test-token", &external2).into())).await.unwrap();
        let handle2 = wait_session(&registry, 1).await;
        handle2.events.send(RealtimeVoiceEvent::Closed { error: Some("provider exploded".into()) }).unwrap();
        assert_eq!(close_code(&mut ws2).await, Some(1000));
        wait_record(&handle2, "session closed", |r| r.closed).await;
        assert_ne!(call_row(&pool, &call2).await.status, "ended", "settled by the callback, not here");
    }).await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn time_warning_fires_once() {
    test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "bridge7").await;
        let emulator = Arc::new(TelephonyEmulator::new());
        let registry: Registry = Arc::new(Mutex::new(Vec::new()));
        let (svc, bridge, _) = rig(&pool, emulator.clone(), fake_factory(registry.clone(), false));
        let call_id = place_with_token(&pool, &svc, &fx, "effect-warn").await;
        let external = call_row(&pool, &call_id).await.external_id.unwrap();
        // Connected a minute ago on a two-minute call: the
        // warning is due in about a second.
        sqlx::query(
            r#"UPDATE phone_calls SET status = 'connected', "maxSeconds" = 120, "connectedAt" = clock_timestamp() - interval '59 seconds' WHERE id = $1"#,
        )
        .bind(&call_id).execute(&pool).await.unwrap();
        let url = serve(PhoneCallPgState::with_bridge(svc.clone(), bridge.clone())).await;
        let mut ws = connect(&url).await;
        ws.send(Message::Text(start_frame(&call_id, "test-token", &external).into())).await.unwrap();
        let handle = wait_session(&registry, 0).await;
        wait_record(&handle, "time warning", |r| {
            r.instructed.iter().any(|t| t.contains("ends in one minute"))
        }).await;
        let count = handle.record.lock().await.instructed.iter().filter(|t| t.contains("ends in one minute")).count();
        assert_eq!(count, 1);
        drop(ws);
    }).await;
}
