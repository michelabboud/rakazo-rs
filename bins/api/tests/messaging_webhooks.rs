//! MSG-8 acceptance 1-13 at the HTTP frame: the router
//! driven via oneshot with a recording registry, sink,
//! installations, name lookups and channel-bot resolver.
//! Case 11 (the archived channel bot) needs the database
//! and is `#[ignore]`d like the other PG suites.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use hmac::{Hmac, Mac};
use serde_json::{Value, json};
use sha2::Sha256;
use tower::ServiceExt;

use rakazo_adapters::messaging_receive::{
    InboundSink, Installation, NameLookup, PlatformConfig, PlatformFamily, SinkFailure,
    SlackInstallations,
};
use rakazo_adapters::messaging_twa::{MessagingInboundMessage, MessagingOutboundStatus};
use rakazo_adapters::object_storage::BoxFuture as ObjBoxFuture;
use rakazo_api::messaging_webhooks::{
    ChannelBotResolver, MessagingWebhookState, ResolvedPlatform, SharedSink, WebhookRegistry,
    router_with_state,
};

const NOW: i64 = 1_700_000_000;
const SLACK_SECRET: &str = "signing-secret";
const TELEGRAM_SECRET: &str = "tgsecret";

#[derive(Clone)]
enum FakeResolved {
    Paused,
    Platform(Box<PlatformConfig>),
}

struct FakeRegistry {
    map: HashMap<String, FakeResolved>,
    calls: Arc<StdMutex<Vec<String>>>,
}

impl WebhookRegistry for FakeRegistry {
    fn resolve<'a>(
        &'a self,
        provider: &'a str,
    ) -> ObjBoxFuture<'a, Result<Option<ResolvedPlatform>, SinkFailure>> {
        Box::pin(async move {
            self.calls.lock().unwrap().push(provider.to_owned());
            Ok(match self.map.get(provider) {
                Some(FakeResolved::Paused) => Some(ResolvedPlatform::Paused),
                Some(FakeResolved::Platform(config)) => {
                    Some(ResolvedPlatform::Platform(config.clone()))
                }
                None => None,
            })
        })
    }
}

#[derive(Clone, Debug)]
enum Recorded {
    Direct(MessagingInboundMessage),
    Group(MessagingInboundMessage),
    TeamChat(MessagingInboundMessage, String),
    Status,
}

#[derive(Default)]
struct RecordingSink {
    attempts: StdMutex<Vec<Recorded>>,
    successes: StdMutex<Vec<Recorded>>,
    fail_next: AtomicBool,
}

impl RecordingSink {
    fn succeed(&self, call: Recorded, fail_armed: bool) -> Result<(), SinkFailure> {
        self.attempts.lock().unwrap().push(call.clone());
        if fail_armed {
            return Err(SinkFailure("recorded failure".into()));
        }
        self.successes.lock().unwrap().push(call);
        Ok(())
    }

    fn take_fail(&self) -> bool {
        self.fail_next.swap(false, Ordering::SeqCst)
    }

    fn successes(&self) -> Vec<Recorded> {
        self.successes.lock().unwrap().clone()
    }
}

impl InboundSink for RecordingSink {
    fn direct<'a>(
        &'a self,
        event: MessagingInboundMessage,
    ) -> ObjBoxFuture<'a, Result<(), SinkFailure>> {
        Box::pin(async move { self.succeed(Recorded::Direct(event), self.take_fail()) })
    }

    fn group<'a>(
        &'a self,
        event: MessagingInboundMessage,
    ) -> ObjBoxFuture<'a, Result<(), SinkFailure>> {
        Box::pin(async move { self.succeed(Recorded::Group(event), self.take_fail()) })
    }

    fn team_chat<'a>(
        &'a self,
        event: MessagingInboundMessage,
        bot_id: String,
    ) -> ObjBoxFuture<'a, Result<(), SinkFailure>> {
        Box::pin(async move { self.succeed(Recorded::TeamChat(event, bot_id), self.take_fail()) })
    }

    fn status<'a>(
        &'a self,
        _event: MessagingOutboundStatus,
    ) -> ObjBoxFuture<'a, Result<(), SinkFailure>> {
        Box::pin(async move { self.succeed(Recorded::Status, self.take_fail()) })
    }
}

#[derive(Default)]
struct FakeInstallations {
    map: StdMutex<HashMap<String, Installation>>,
    gets: AtomicUsize,
    removes: StdMutex<Vec<String>>,
}

impl SlackInstallations for FakeInstallations {
    fn get<'a>(
        &'a self,
        workspace_id: &'a str,
    ) -> ObjBoxFuture<'a, Result<Option<Installation>, SinkFailure>> {
        Box::pin(async move {
            self.gets.fetch_add(1, Ordering::SeqCst);
            Ok(self.map.lock().unwrap().get(workspace_id).cloned())
        })
    }

    fn remove<'a>(&'a self, workspace_id: &'a str) -> ObjBoxFuture<'a, Result<(), SinkFailure>> {
        Box::pin(async move {
            self.removes.lock().unwrap().push(workspace_id.to_owned());
            self.map.lock().unwrap().remove(workspace_id);
            Ok(())
        })
    }
}

#[derive(Default)]
struct FakeNames {
    channels: HashMap<String, Option<String>>,
    users: HashMap<String, Option<String>>,
    calls: AtomicUsize,
}

impl NameLookup for FakeNames {
    fn channel_name<'a>(
        &'a self,
        _token: &'a str,
        channel_id: &'a str,
    ) -> ObjBoxFuture<'a, Option<String>> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.channels.get(channel_id).cloned().flatten()
        })
    }

    fn user_name<'a>(
        &'a self,
        _token: &'a str,
        user_id: &'a str,
    ) -> ObjBoxFuture<'a, Option<String>> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.users.get(user_id).cloned().flatten()
        })
    }
}

struct FakeChannelBots {
    answer: StdMutex<String>,
}

impl ChannelBotResolver for FakeChannelBots {
    fn resolve<'a>(
        &'a self,
        _workspace_id: &'a str,
        _conversation_key: &'a str,
        _installation_bot_id: &'a str,
    ) -> ObjBoxFuture<'a, Result<String, SinkFailure>> {
        Box::pin(async move { Ok(self.answer.lock().unwrap().clone()) })
    }
}

fn slack_static() -> PlatformConfig {
    PlatformConfig {
        provider: "slack".into(),
        adapter_name: "slack".into(),
        family: PlatformFamily::Slack,
        groups_enabled: true,
        workspace_mode: false,
        signing_secret: Some(SLACK_SECRET.into()),
        webhook_secret: None,
        bot_token: Some("xoxb-test".into()),
        bot_username: None,
        bot_user_id: None,
        bot_id: Some("B1".into()),
        options: BTreeMap::new(),
    }
}

fn slack_workspace() -> PlatformConfig {
    PlatformConfig {
        workspace_mode: true,
        bot_token: None,
        bot_id: None,
        ..slack_static()
    }
}

fn telegram(provider: &str, groups_enabled: bool) -> PlatformConfig {
    PlatformConfig {
        provider: provider.into(),
        adapter_name: "telegram".into(),
        family: PlatformFamily::Telegram,
        groups_enabled,
        workspace_mode: false,
        signing_secret: None,
        webhook_secret: Some(TELEGRAM_SECRET.into()),
        bot_token: Some("110:ABC".into()),
        bot_username: Some("rakazo_bot".into()),
        bot_user_id: Some("42".into()),
        bot_id: None,
        options: BTreeMap::new(),
    }
}

fn installation(workspace_id: &str) -> Installation {
    Installation {
        id: format!("inst-{workspace_id}"),
        workspace_id: workspace_id.into(),
        space_id: "space-1".into(),
        bot_id: "bot-1".into(),
        credential: "xoxb-inst".into(),
        bot_user_id: Some("BWS".into()),
    }
}

struct Fixture {
    app: Router,
    sink: Arc<RecordingSink>,
    installations: Arc<FakeInstallations>,
    names: Arc<FakeNames>,
    registry_calls: Arc<StdMutex<Vec<String>>>,
}

fn fixture(
    platforms: HashMap<String, FakeResolved>,
    installations: HashMap<String, Installation>,
    names: FakeNames,
    channel_bot: &str,
    team_chat_bot_id: Option<&str>,
) -> Fixture {
    let sink = Arc::new(RecordingSink::default());
    let installations = Arc::new(FakeInstallations {
        map: StdMutex::new(installations),
        gets: AtomicUsize::new(0),
        removes: StdMutex::new(Vec::new()),
    });
    let names = Arc::new(names);
    let registry_calls = Arc::new(StdMutex::new(Vec::new()));
    let registry = Arc::new(FakeRegistry {
        map: platforms,
        calls: registry_calls.clone(),
    });
    // The production SharedSink wraps the recording sink,
    // as in state_from_env.
    let shared: Arc<dyn InboundSink> = Arc::new(SharedSink::new(sink.clone()));
    let state = MessagingWebhookState::new(
        registry,
        shared,
        installations.clone(),
        names.clone(),
        Arc::new(FakeChannelBots {
            answer: StdMutex::new(channel_bot.to_owned()),
        }),
        team_chat_bot_id.map(str::to_owned),
        Arc::new(|| NOW),
    );
    Fixture {
        app: router_with_state(state),
        sink,
        installations,
        names,
        registry_calls,
    }
}

fn sign(secret: &str, timestamp: i64, body: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("hmac key");
    mac.update(format!("v0:{timestamp}:").as_bytes());
    mac.update(body);
    format!("v0={:x}", mac.finalize().into_bytes())
}

fn slack_headers(secret: &str, timestamp: i64, body: &[u8]) -> Vec<(String, String)> {
    vec![
        ("x-slack-request-timestamp".into(), timestamp.to_string()),
        ("x-slack-signature".into(), sign(secret, timestamp, body)),
    ]
}

async fn post(
    app: Router,
    uri: &str,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
) -> (StatusCode, String) {
    let mut builder = Request::builder().method("POST").uri(uri);
    for (name, value) in &headers {
        builder = builder.header(name.as_str(), value.as_str());
    }
    let response = app
        .oneshot(builder.body(Body::from(body)).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

fn slack_body(event: Value) -> Vec<u8> {
    json!({"type": "event_callback", "team_id": "T1", "event": event})
        .to_string()
        .into_bytes()
}

fn slack_message(channel: &str, channel_type: &str, user: &str, text: &str) -> Value {
    json!({
        "type": "message",
        "channel": channel,
        "channel_type": channel_type,
        "user": user,
        "text": text,
        "ts": "1700000000.000100"
    })
}

fn telegram_body(message: Value) -> Vec<u8> {
    json!({"update_id": 7, "message": message})
        .to_string()
        .into_bytes()
}

fn telegram_message(chat_id: i64, chat_type: &str, from_id: i64, text: &str) -> Value {
    json!({
        "message_id": 5,
        "from": {"id": from_id, "first_name": "Ann"},
        "chat": {"id": chat_id, "type": chat_type, "title": "Room"},
        "date": NOW - 5,
        "text": text
    })
}

fn telegram_headers(secret: &str) -> Vec<(String, String)> {
    vec![("x-telegram-bot-api-secret-token".into(), secret.into())]
}

fn slack_fixture() -> Fixture {
    fixture(
        HashMap::from([(
            "slack".into(),
            FakeResolved::Platform(Box::new(slack_static())),
        )]),
        HashMap::new(),
        FakeNames::default(),
        "bot-1",
        None,
    )
}

#[tokio::test]
async fn slack_signature_gate() {
    let fx = slack_fixture();
    let body = slack_body(slack_message("D1", "im", "U9", "hello"));
    let uri = "/api/v1/messaging/webhook/slack";

    let headers = slack_headers(SLACK_SECRET, NOW, &body);
    let (status, _) = post(fx.app.clone(), uri, headers, body.clone()).await;
    assert_eq!(status, StatusCode::OK);

    let tampered = slack_headers("wrong-secret", NOW, &body);
    let (status, _) = post(fx.app.clone(), uri, tampered, body.clone()).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    for timestamp in [NOW - 301, NOW + 301] {
        let headers = slack_headers(SLACK_SECRET, timestamp, &body);
        let (status, _) = post(fx.app.clone(), uri, headers, body.clone()).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    let (status, _) = post(fx.app.clone(), uri, Vec::new(), body.clone()).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let short = vec![
        ("x-slack-request-timestamp".into(), NOW.to_string()),
        ("x-slack-signature".into(), "v0=abcd".into()),
    ];
    let (status, _) = post(fx.app.clone(), uri, short, body).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Only the valid delivery reached the sink.
    assert_eq!(fx.sink.successes().len(), 1);
}

#[tokio::test]
async fn refusal_never_reaches_dependencies() {
    let fx = slack_fixture();
    let body = slack_body(slack_message("D1", "im", "U9", "hello"));
    let headers = slack_headers("wrong-secret", NOW, &body);
    let (status, _) = post(
        fx.app.clone(),
        "/api/v1/messaging/webhook/slack",
        headers,
        body,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(fx.sink.attempts.lock().unwrap().is_empty());
    assert_eq!(fx.installations.gets.load(Ordering::SeqCst), 0);
    assert_eq!(fx.names.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn telegram_secret_gate_and_unmounted_bot() {
    let fx = fixture(
        HashMap::from([(
            "telegram".into(),
            FakeResolved::Platform(Box::new(telegram("telegram", true))),
        )]),
        HashMap::new(),
        FakeNames::default(),
        "bot-1",
        None,
    );
    let body = telegram_body(telegram_message(100, "private", 9, "hi"));

    let (status, _) = post(
        fx.app.clone(),
        "/api/v1/messaging/webhook/telegram",
        telegram_headers(TELEGRAM_SECRET),
        body.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _) = post(
        fx.app.clone(),
        "/api/v1/messaging/webhook/telegram",
        telegram_headers("nope"),
        body.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, _) = post(
        fx.app.clone(),
        "/api/v1/messaging/webhook/telegram",
        Vec::new(),
        body,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // A bot id the registry does not mount is a 404.
    let (status, text) = post(
        fx.app.clone(),
        "/api/v1/messaging/webhook/telegram-999",
        telegram_headers(TELEGRAM_SECRET),
        telegram_body(telegram_message(100, "private", 9, "hi")),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(text.contains("Unknown provider"));
}

#[tokio::test]
async fn slack_url_verification_challenge() {
    let fx = slack_fixture();
    let body = json!({"type": "url_verification", "challenge": "abc123"})
        .to_string()
        .into_bytes();
    let headers = slack_headers(SLACK_SECRET, NOW, &body);
    let (status, text) = post(
        fx.app.clone(),
        "/api/v1/messaging/webhook/slack",
        headers,
        body.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(text.contains("abc123"));

    // Unsigned challenges are refused before the body is read.
    let (status, _) = post(
        fx.app.clone(),
        "/api/v1/messaging/webhook/slack",
        Vec::new(),
        body,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn slack_workspace_lifecycle() {
    let fx = fixture(
        HashMap::from([(
            "slack".into(),
            FakeResolved::Platform(Box::new(slack_workspace())),
        )]),
        HashMap::from([("T1".into(), installation("T1"))]),
        FakeNames::default(),
        "bot-1",
        None,
    );
    let uri = "/api/v1/messaging/webhook/slack";

    // Missing team id in workspace mode is a 400.
    let body = json!({"type": "event_callback", "event": slack_message("D1", "im", "U9", "hi")})
        .to_string()
        .into_bytes();
    let (status, _) = post(
        fx.app.clone(),
        uri,
        slack_headers(SLACK_SECRET, NOW, &body),
        body,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Unknown installation: 200 with an empty body, no sink call.
    let unknown = json!({"type": "event_callback", "team_id": "TUNKNOWN", "event": slack_message("D1", "im", "U9", "hi")})
        .to_string()
        .into_bytes();
    let (status, text) = post(
        fx.app.clone(),
        uri,
        slack_headers(SLACK_SECRET, NOW, &unknown),
        unknown,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(text.is_empty());
    assert!(fx.sink.attempts.lock().unwrap().is_empty());

    // Uninstall removes the row, then deliveries answer empty.
    let uninstall = json!({"type": "app_uninstalled", "team_id": "T1"})
        .to_string()
        .into_bytes();
    let (status, _) = post(
        fx.app.clone(),
        uri,
        slack_headers(SLACK_SECRET, NOW, &uninstall),
        uninstall,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        fx.installations.removes.lock().unwrap().clone(),
        vec!["T1".to_owned()]
    );

    let after = slack_body(slack_message("D1", "im", "U9", "hi"));
    let (status, text) = post(
        fx.app.clone(),
        uri,
        slack_headers(SLACK_SECRET, NOW, &after),
        after,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(text.is_empty());
    assert!(fx.sink.attempts.lock().unwrap().is_empty());
}

#[tokio::test]
async fn mismatched_workspace_is_a_500_without_sink() {
    let mut mismatched = installation("T1");
    mismatched.workspace_id = "TOTHER".into();
    let fx = fixture(
        HashMap::from([(
            "slack".into(),
            FakeResolved::Platform(Box::new(slack_workspace())),
        )]),
        HashMap::from([("T1".into(), mismatched)]),
        FakeNames::default(),
        "bot-1",
        None,
    );
    let body = slack_body(slack_message("D1", "im", "U9", "hi"));
    let (status, _) = post(
        fx.app.clone(),
        "/api/v1/messaging/webhook/slack",
        slack_headers(SLACK_SECRET, NOW, &body),
        body,
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(fx.sink.attempts.lock().unwrap().is_empty());
}

#[tokio::test]
async fn body_frame_caps() {
    let fx = slack_fixture();
    let uri = "/api/v1/messaging/webhook/slack";

    // Exactly 256 KiB passes.
    let base = slack_body(slack_message("D1", "im", "U9", ""));
    let padding = 256 * 1024 - base.len();
    let body = slack_body(slack_message("D1", "im", "U9", &"x".repeat(padding)));
    assert_eq!(body.len(), 256 * 1024);
    let (status, _) = post(
        fx.app.clone(),
        uri,
        slack_headers(SLACK_SECRET, NOW, &body),
        body,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // One byte over is a 413, with the declared length honored.
    let over = slack_body(slack_message("D1", "im", "U9", &"x".repeat(padding + 1)));
    let (status, _) = post(
        fx.app.clone(),
        uri,
        slack_headers(SLACK_SECRET, NOW, &over),
        over.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);

    // And without a declared length, the streamed cap trips instead.
    let request = Request::builder()
        .method("POST")
        .uri(uri)
        .header("x-slack-request-timestamp", NOW.to_string())
        .header("x-slack-signature", sign(SLACK_SECRET, NOW, &over))
        .body(Body::new(http_body_util::StreamBody::new(
            futures_util::stream::once(async move {
                Ok::<_, std::convert::Infallible>(http_body::Frame::data(bytes::Bytes::from(over)))
            }),
        )))
        .unwrap();
    let response = fx.app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn sink_failure_answers_500_then_redelivery_succeeds() {
    let fx = slack_fixture();
    let body = slack_body(slack_message("D1", "im", "U9", "hello"));
    fx.sink.fail_next.store(true, Ordering::SeqCst);
    let (status, _) = post(
        fx.app.clone(),
        "/api/v1/messaging/webhook/slack",
        slack_headers(SLACK_SECRET, NOW, &body),
        body.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(fx.sink.successes().len(), 0);

    let (status, _) = post(
        fx.app.clone(),
        "/api/v1/messaging/webhook/slack",
        slack_headers(SLACK_SECRET, NOW, &body),
        body,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(fx.sink.successes().len(), 1);
    assert_eq!(fx.sink.attempts.lock().unwrap().len(), 2);
}

fn telegram_fixture(groups_enabled: bool) -> Fixture {
    fixture(
        HashMap::from([(
            "telegram".into(),
            FakeResolved::Platform(Box::new(telegram("telegram", groups_enabled))),
        )]),
        HashMap::new(),
        FakeNames::default(),
        "bot-1",
        None,
    )
}

#[tokio::test]
async fn slack_decode_rules() {
    let mut names = FakeNames::default();
    names.users.insert("U9".into(), Some("Ann".into()));
    names.channels.insert("C1".into(), Some("general".into()));
    let fx = fixture(
        HashMap::from([(
            "slack".into(),
            FakeResolved::Platform(Box::new(slack_static())),
        )]),
        HashMap::new(),
        names,
        "bot-1",
        Some("env-bot"),
    );
    let uri = "/api/v1/messaging/webhook/slack";

    // DM with a link and a mention.
    let body = slack_body(slack_message(
        "D1",
        "im",
        "U9",
        "see <https://example.com/a|docs> and <@U9>",
    ));
    let (status, _) = post(
        fx.app.clone(),
        uri,
        slack_headers(SLACK_SECRET, NOW, &body),
        body,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let calls = fx.sink.successes();
    assert_eq!(calls.len(), 1);
    match &calls[0] {
        Recorded::Direct(msg) => {
            assert_eq!(msg.content, "see docs (https://example.com/a) and @Ann");
            assert_eq!(msg.handle, "1700000000.000100");
            assert_eq!(msg.thread_id, "slack:D1");
            assert_eq!(msg.from, "U9");
            assert_eq!(msg.from_label.as_deref(), Some("Ann"));
        }
        other => panic!("expected direct, got {other:?}"),
    }

    // The bot's own message is ignored.
    let own = json!({
        "type": "message", "subtype": "bot_message", "channel": "C1",
        "channel_type": "channel", "user": "B1", "text": "mine", "ts": "1.2"
    });
    let body = slack_body(own);
    let (status, _) = post(
        fx.app.clone(),
        uri,
        slack_headers(SLACK_SECRET, NOW, &body),
        body,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(fx.sink.successes().len(), 1);
}

#[tokio::test]
async fn telegram_decode_rules() {
    let fx = telegram_fixture(true);
    let uri = "/api/v1/messaging/webhook/telegram";

    // channel_post is dropped.
    let update =
        json!({"update_id": 8, "channel_post": telegram_message(-1001, "channel", 9, "announce")});
    let (status, _) = post(
        fx.app.clone(),
        uri,
        telegram_headers(TELEGRAM_SECRET),
        update.to_string().into_bytes(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(fx.sink.successes().is_empty());

    // A topic thread keeps its id.
    let mut topic = telegram_message(-1001, "supergroup", 9, "in topic");
    topic["message_thread_id"] = json!(77);
    topic["is_topic_message"] = json!(true);
    let (status, _) = post(
        fx.app.clone(),
        uri,
        telegram_headers(TELEGRAM_SECRET),
        telegram_body(topic),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    match &fx.sink.successes()[0] {
        Recorded::Group(msg) => {
            assert_eq!(msg.thread_id, "telegram:-1001:77");
            assert_eq!(msg.handle, "5");
        }
        other => panic!("expected group, got {other:?}"),
    }

    // A plain reply collapses (no thread id).
    let mut reply = telegram_message(-1001, "supergroup", 9, "plain reply");
    reply["message_id"] = json!(6);
    reply["reply_to_message"] = json!({"message_id": 44});
    let (status, _) = post(
        fx.app.clone(),
        uri,
        telegram_headers(TELEGRAM_SECRET),
        telegram_body(reply),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    match &fx.sink.successes()[1] {
        Recorded::Group(msg) => assert_eq!(msg.thread_id, "telegram:-1001"),
        other => panic!("expected group, got {other:?}"),
    }

    // Another member leaving rides the message as departures.
    let mut left = telegram_message(-1001, "supergroup", 42, "");
    left["message_id"] = json!(7);
    left["left_chat_member"] = json!({"id": 55, "first_name": "Bob"});
    left["text"] = Value::Null;
    let (status, _) = post(
        fx.app.clone(),
        uri,
        telegram_headers(TELEGRAM_SECRET),
        telegram_body(left),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    match &fx.sink.successes()[2] {
        Recorded::Group(msg) => {
            let departures = msg.departures.as_ref().expect("departures");
            assert_eq!(departures.addresses, vec!["55".to_owned()]);
            assert!(!departures.bot_left);
        }
        other => panic!("expected group with departures, got {other:?}"),
    }

    let mut self_left = telegram_message(-1001, "supergroup", 42, "");
    self_left["message_id"] = json!(8);
    self_left["left_chat_member"] = json!({"id": 42, "first_name": "Rakazo"});
    self_left["text"] = Value::Null;
    let (status, _) = post(
        fx.app.clone(),
        uri,
        telegram_headers(TELEGRAM_SECRET),
        telegram_body(self_left),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    // The bot leaving rides the message too (bot_left).
    assert_eq!(fx.sink.successes().len(), 4);
    match &fx.sink.successes()[3] {
        Recorded::Group(msg) => {
            let departures = msg.departures.as_ref().expect("departures");
            assert!(departures.addresses.is_empty());
            assert!(departures.bot_left);
        }
        other => panic!("expected group with bot_left, got {other:?}"),
    }

    // /start with a code is the one command kept; /help is dropped.
    let mut start = telegram_message(100, "private", 9, "/start CODE7");
    start["message_id"] = json!(9);
    start["entities"] = json!([{"type": "bot_command", "offset": 0, "length": 6}]);
    let (status, _) = post(
        fx.app.clone(),
        uri,
        telegram_headers(TELEGRAM_SECRET),
        telegram_body(start),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    match &fx.sink.successes()[4] {
        Recorded::Direct(msg) => assert_eq!(msg.content, "/start CODE7"),
        other => panic!("expected direct, got {other:?}"),
    }
    let mut help = telegram_message(100, "private", 9, "/help");
    help["message_id"] = json!(10);
    help["entities"] = json!([{"type": "bot_command", "offset": 0, "length": 5}]);
    let (status, _) = post(
        fx.app.clone(),
        uri,
        telegram_headers(TELEGRAM_SECRET),
        telegram_body(help),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(fx.sink.successes().len(), 5);
}

#[tokio::test]
async fn room_routing_kinds() {
    // Static Slack channel with the static bot configured:
    // a team-chat room on that bot.
    let fx = fixture(
        HashMap::from([(
            "slack".into(),
            FakeResolved::Platform(Box::new(slack_static())),
        )]),
        HashMap::new(),
        FakeNames {
            channels: HashMap::from([("C1".into(), Some("general".into()))]),
            ..FakeNames::default()
        },
        "bot-1",
        Some("env-bot"),
    );
    let body = slack_body(slack_message("C1", "channel", "U9", "hi team"));
    let (status, _) = post(
        fx.app.clone(),
        "/api/v1/messaging/webhook/slack",
        slack_headers(SLACK_SECRET, NOW, &body),
        body,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    match &fx.sink.successes()[0] {
        Recorded::TeamChat(msg, bot) => {
            assert_eq!(bot, "env-bot");
            assert_eq!(msg.channel_name.as_deref(), Some("general"));
        }
        other => panic!("expected team chat, got {other:?}"),
    }

    // Installation-backed channel: the channel's current bot
    // is resolved through the dependency.
    let fx = fixture(
        HashMap::from([(
            "slack".into(),
            FakeResolved::Platform(Box::new(slack_workspace())),
        )]),
        HashMap::from([("T1".into(), installation("T1"))]),
        FakeNames {
            channels: HashMap::from([("C1".into(), Some("general".into()))]),
            ..FakeNames::default()
        },
        "bot-9",
        None,
    );
    let body = slack_body(slack_message("C1", "channel", "U9", "hi team"));
    let (status, _) = post(
        fx.app.clone(),
        "/api/v1/messaging/webhook/slack",
        slack_headers(SLACK_SECRET, NOW, &body),
        body,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    match &fx.sink.successes()[0] {
        Recorded::TeamChat(_, bot) => assert_eq!(bot, "bot-9"),
        other => panic!("expected team chat, got {other:?}"),
    }

    // Telegram groups off: group messages are ignored.
    let fx = telegram_fixture(false);
    let (status, _) = post(
        fx.app.clone(),
        "/api/v1/messaging/webhook/telegram",
        telegram_headers(TELEGRAM_SECRET),
        telegram_body(telegram_message(-1001, "supergroup", 9, "group hi")),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(fx.sink.successes().is_empty());

    // A named Telegram bot threads under its provider name.
    let fx = fixture(
        HashMap::from([(
            "telegram-work".into(),
            FakeResolved::Platform(Box::new(telegram("telegram-work", true))),
        )]),
        HashMap::new(),
        FakeNames::default(),
        "bot-1",
        None,
    );
    let mut msg = telegram_message(-1001, "supergroup", 9, "work topic");
    msg["message_thread_id"] = json!(77);
    msg["is_topic_message"] = json!(true);
    let (status, _) = post(
        fx.app.clone(),
        "/api/v1/messaging/webhook/telegram-work",
        telegram_headers(TELEGRAM_SECRET),
        telegram_body(msg),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    match &fx.sink.successes()[0] {
        Recorded::Group(msg) => {
            assert_eq!(msg.handle, "5");
            assert_eq!(msg.provider, "telegram-work");
            assert_eq!(msg.thread_id, "telegram-work:-1001:77");
        }
        other => panic!("expected group, got {other:?}"),
    }
}

#[tokio::test]
async fn unknown_paused_and_phone_equality() {
    let sendblue = PlatformConfig {
        provider: "sendblue".into(),
        adapter_name: "sendblue".into(),
        family: PlatformFamily::Other,
        groups_enabled: false,
        workspace_mode: false,
        signing_secret: None,
        webhook_secret: None,
        bot_token: Some("sb-token".into()),
        bot_username: None,
        bot_user_id: None,
        bot_id: None,
        options: BTreeMap::new(),
    };
    let fx = fixture(
        HashMap::from([
            ("slack".into(), FakeResolved::Paused),
            (
                "sendblue".into(),
                FakeResolved::Platform(Box::new(sendblue)),
            ),
        ]),
        HashMap::new(),
        FakeNames::default(),
        "bot-1",
        None,
    );

    let (status, text) = post(
        fx.app.clone(),
        "/api/v1/messaging/webhook/unknown",
        Vec::new(),
        b"{}".to_vec(),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(text.contains("Unknown provider"));

    let body = slack_body(slack_message("D1", "im", "U9", "hi"));
    let (status, text) = post(
        fx.app.clone(),
        "/api/v1/messaging/webhook/slack",
        slack_headers(SLACK_SECRET, NOW, &body),
        body,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(text.contains("Messaging provider paused"));

    // The legacy phone route mounts the same sendblue platform.
    let (phone_status, _) = post(
        fx.app.clone(),
        "/api/v1/phone/webhook",
        Vec::new(),
        b"{}".to_vec(),
    )
    .await;
    let (messaging_status, _) = post(
        fx.app.clone(),
        "/api/v1/messaging/webhook/sendblue",
        Vec::new(),
        b"{}".to_vec(),
    )
    .await;
    assert_eq!(phone_status, messaging_status);
    assert_eq!(phone_status, StatusCode::INTERNAL_SERVER_ERROR);
    let calls = fx.registry_calls.lock().unwrap().clone();
    assert_eq!(calls.iter().filter(|p| p.as_str() == "sendblue").count(), 2);
    assert!(!calls.iter().any(|p| p.as_str() == "phone"));
}

fn album_part(message_id: i64, caption: Option<&str>) -> Vec<u8> {
    let mut msg = telegram_message(-1001, "supergroup", 9, "");
    msg["message_id"] = json!(message_id);
    msg["media_group_id"] = json!("album-1");
    msg["photo"] = json!([{
        "file_id": format!("file-{message_id}"),
        "file_unique_id": format!("uniq-{message_id}"),
        "file_size": 100,
        "width": 10,
        "height": 10
    }]);
    if let Some(caption) = caption {
        msg["caption"] = json!(caption);
    } else {
        msg["text"] = Value::Null;
    }
    telegram_body(msg)
}

#[tokio::test]
async fn album_parts_deliver_one_event() {
    let fx = telegram_fixture(true);
    let uri = "/api/v1/messaging/webhook/telegram";
    let started = std::time::Instant::now();
    let mut handles = Vec::new();
    for body in [
        album_part(11, None),
        album_part(12, Some("the album")),
        album_part(13, None),
    ] {
        let app = fx.app.clone();
        handles.push(tokio::spawn(async move {
            post(app, uri, telegram_headers(TELEGRAM_SECRET), body).await
        }));
    }
    for handle in handles {
        let (status, _) = handle.await.unwrap();
        assert_eq!(status, StatusCode::OK);
    }
    // Every part waited for the settle window.
    assert!(started.elapsed() >= std::time::Duration::from_millis(900));

    let calls = fx.sink.successes();
    assert_eq!(calls.len(), 1);
    match &calls[0] {
        Recorded::Group(msg) => {
            assert_eq!(msg.content, "the album");
            let names: Vec<&str> = msg.attachments.iter().map(|a| a.name.as_str()).collect();
            assert_eq!(msg.handle, "13");
            assert_eq!(names, vec!["photo", "photo", "photo"]);
        }
        other => panic!("expected group, got {other:?}"),
    }
}

#[tokio::test]
async fn album_failure_is_shared_then_redelivery_succeeds() {
    let fx = telegram_fixture(true);
    let uri = "/api/v1/messaging/webhook/telegram";
    fx.sink.fail_next.store(true, Ordering::SeqCst);
    let mut handles = Vec::new();
    for body in [album_part(21, None), album_part(22, Some("cap"))] {
        let app = fx.app.clone();
        handles.push(tokio::spawn(async move {
            post(app, uri, telegram_headers(TELEGRAM_SECRET), body).await
        }));
    }
    for handle in handles {
        let (status, _) = handle.await.unwrap();
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    }
    // The shared in-flight execution answered every part.
    assert_eq!(fx.sink.attempts.lock().unwrap().len(), 1);
    assert!(fx.sink.successes().is_empty());

    let (status, _) = post(
        fx.app.clone(),
        uri,
        telegram_headers(TELEGRAM_SECRET),
        album_part(21, None),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(fx.sink.successes().len(), 1);
}

#[ignore]
#[tokio::test]
async fn archived_channel_bot_is_replaced_once() {
    use rakazo_api::messaging_webhooks::DbChannelBotResolver;
    use sqlx::postgres::PgPoolOptions;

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
    rakazo_db::PgJobQueue::new(pool.clone())
        .migrate()
        .await
        .expect("jobs schema");

    let run = uniq("w14");
    let space = format!("space_{run}");
    let user = format!("user_{run}");
    let archived = format!("bot_old_{run}");
    let replacement = format!("bot_new_{run}");
    for sql in [
        (
            r#"INSERT INTO organization (id, slug, name, "createdAt") VALUES ($1,$1,'Org',now()) ON CONFLICT (id) DO NOTHING"#,
            vec![space.clone()],
        ),
        (
            r#"INSERT INTO spaces (id, "organizationId", name) VALUES ($1,$2,'Space') ON CONFLICT (id) DO NOTHING"#,
            vec![space.clone(), space.clone()],
        ),
        (
            r#"INSERT INTO "user" (id, name, email, "updatedAt") VALUES ($1,$2,$3,now()) ON CONFLICT (id) DO NOTHING"#,
            vec![
                user.clone(),
                "Owner".into(),
                format!("{user}@example.invalid"),
            ],
        ),
    ] {
        let mut query = sqlx::query(sql.0);
        for value in &sql.1[..sql.1.len() - 1] {
            query = query.bind(value);
        }
        query
            .bind(&sql.1[sql.1.len() - 1])
            .execute(&pool)
            .await
            .expect("seed org row");
    }
    for (bot, archived_at) in [(&archived, true), (&replacement, false)] {
        sqlx::query(
            r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "archivedAt", "updatedAt")
               VALUES ($1,$2,$3,'Bot','blue','shared',$4,now()) ON CONFLICT (id) DO NOTHING"#,
        )
        .bind(bot)
        .bind(&space)
        .bind(&user)
        .bind(if archived_at {
            Some(chrono::Utc::now().naive_utc())
        } else {
            None
        })
        .execute(&pool)
        .await
        .expect("seed bot");
    }
    let workspace = format!("T-{run}");
    sqlx::query(
        r#"INSERT INTO external_conversations
             (id, provider, "workspaceId", "externalKey", "conversationId",
              "displayName", "spaceId", "botId", "userId", "updatedAt")
           VALUES ($1,'slack',$2,$3,$4,'general',$5,$6,$7,now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(format!("conv_old_{run}"))
    .bind(&workspace)
    .bind(format!("slack:{workspace}:C1"))
    .bind(format!("thread_old_{run}"))
    .bind(&space)
    .bind(&archived)
    .bind(&user)
    .execute(&pool)
    .await
    .expect("seed conversation");
    sqlx::query(
        r#"INSERT INTO external_conversations
             (id, provider, "workspaceId", "externalKey", "conversationId",
              "displayName", "spaceId", "botId", "userId", "updatedAt")
           VALUES ($1,'slack',$2,$3,$4,'random',$5,$6,$7,now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(format!("conv_live_{run}"))
    .bind(&workspace)
    .bind(format!("slack:{workspace}:C2"))
    .bind(format!("thread_live_{run}"))
    .bind(&space)
    .bind(&replacement)
    .bind(&user)
    .execute(&pool)
    .await
    .expect("seed live conversation");

    // The installation bot is the live replacement bot.
    let resolver = DbChannelBotResolver::new(pool.clone());
    let key_c1 = format!("slack:{workspace}:C1");
    let first = resolver.resolve(&workspace, &key_c1, &replacement);
    let second = resolver.resolve(&workspace, &key_c1, &replacement);
    let (one, two) = tokio::join!(first, second);
    assert_eq!(one.expect("resolve one"), replacement);
    assert_eq!(two.expect("resolve two"), replacement);

    let rebound: String =
        sqlx::query_scalar(r#"SELECT "botId" FROM external_conversations WHERE id = $1"#)
            .bind(format!("conv_old_{run}"))
            .fetch_one(&pool)
            .await
            .expect("read rebound bot");
    assert_eq!(rebound, replacement);

    // A channel whose bot is still live is returned untouched.
    let key_c2 = format!("slack:{workspace}:C2");
    let live = resolver
        .resolve(&workspace, &key_c2, &replacement)
        .await
        .expect("resolve live");
    assert_eq!(live, replacement);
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
