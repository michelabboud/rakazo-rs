//! MSG-24 acceptance (stream half): first frames, the scope
//! table and gates, alerts, roster following, session
//! revocation, and the failure hold (Z6–Z13).

use std::collections::HashSet;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use axum::Extension;
use axum::body::{Body, Bytes};
use axum::http::{Request, StatusCode};
use futures_util::{Stream, StreamExt};
use rakazo_api::auth_guard::{ActorContext, ActorResolver};
use rakazo_api::notifications_stream::{NotificationsStreamState, router_with_state};
use rakazo_contracts::ids::{Actor, Id};
use rakazo_db::PgJobQueue;
use rakazo_db::realtime::{Realtime, publish};
use serde_json::{Value, json};
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use tower::ServiceExt;

async fn connect() -> PgPool {
    let url = std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test");
    let pool = PgPoolOptions::new()
        .max_connections(8)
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
            .map(|value| value.as_nanos())
            .unwrap_or(0)
    )
}

/// Restores an environment variable on drop (tests run
/// `--test-threads=1`).
struct EnvGuard {
    key: &'static str,
    previous: Option<String>,
}

impl EnvGuard {
    fn set(key: &'static str, value: Option<&str>) -> Self {
        let previous = std::env::var(key).ok();
        // SAFETY: the PG suites run single-threaded.
        unsafe {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
        Self { key, previous }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        // SAFETY: the PG suites run single-threaded.
        unsafe {
            match &self.previous {
                Some(value) => std::env::set_var(self.key, value),
                None => std::env::remove_var(self.key),
            }
        }
    }
}

fn actor_ctx(user: &str, space: &str, session: &str, native: Option<&str>) -> ActorContext {
    ActorContext {
        actor: Actor {
            user_id: Id::new(user.to_owned()).unwrap(),
            space_id: Id::new(space.to_owned()).unwrap(),
            email: format!("{user}@example.test"),
            is_deployment_owner: false,
        },
        session_id: Some(session.to_owned()),
        space_paused: Some(false),
        user_labs: Vec::new(),
        browser_session_cookie: None,
        native_session_id: native.map(str::to_owned),
    }
}

#[derive(Debug, PartialEq)]
enum ReadResult {
    Frame(Value),
    Timeout,
    Closed,
}

struct SseReader {
    stream: Pin<Box<dyn Stream<Item = Result<Bytes, axum::Error>> + Send>>,
    buffer: String,
}

impl SseReader {
    fn new(body: Body) -> Self {
        Self {
            stream: Box::pin(body.into_data_stream()),
            buffer: String::new(),
        }
    }

    async fn next_frame(&mut self, timeout: Duration) -> ReadResult {
        loop {
            if let Some(pos) = self.buffer.find("\n\n") {
                let raw: String = self.buffer.drain(..pos + 2).collect();
                let mut data = String::new();
                for line in raw.lines() {
                    if let Some(rest) = line.strip_prefix("data:") {
                        data.push_str(rest.trim_start());
                    }
                }
                if let Ok(value) = serde_json::from_str::<Value>(&data) {
                    return ReadResult::Frame(value.get("json").cloned().unwrap_or(value));
                }
                continue;
            }
            match tokio::time::timeout(timeout, self.stream.next()).await {
                Ok(Some(Ok(bytes))) => self.buffer.push_str(&String::from_utf8_lossy(&bytes)),
                Ok(Some(Err(_))) | Ok(None) => return ReadResult::Closed,
                Err(_elapsed) => return ReadResult::Timeout,
            }
        }
    }

    fn type_of(frame: &Value) -> Option<String> {
        frame.get("type").and_then(Value::as_str).map(str::to_owned)
    }
}

struct Fx {
    org: String,
    space: String,
    user: String,
    other: String,
    bot: String,
    shared_thread: String,
    own_private: String,
    other_private: String,
    session: String,
}

async fn setup(pool: &PgPool, tag: &str) -> Fx {
    let run = uniq(tag);
    let fx = Fx {
        org: format!("org_{run}"),
        space: format!("space_{run}"),
        user: format!("user_{run}"),
        other: format!("other_{run}"),
        bot: format!("bot_{run}"),
        shared_thread: format!("shared_{run}"),
        own_private: format!("ownpriv_{run}"),
        other_private: format!("otherpriv_{run}"),
        session: format!("sess_{run}"),
    };
    let ins = |sql: &'static str| sqlx::query(sql);
    ins(r#"INSERT INTO organization (id, slug, name, "createdAt") VALUES ($1,$1,'Org',now()) ON CONFLICT (id) DO NOTHING"#)
        .bind(&fx.org).execute(pool).await.expect("org");
    ins(r#"INSERT INTO spaces (id, "organizationId", name, "createdAt") VALUES ($1,$2,'Space',now()) ON CONFLICT (id) DO NOTHING"#)
        .bind(&fx.space).bind(&fx.org).execute(pool).await.expect("space");
    for (user, name) in [(&fx.user, "Uma User"), (&fx.other, "Otto Other")] {
        ins(r#"INSERT INTO "user" (id, name, email, timezone, "updatedAt") VALUES ($1,$2,$3,'UTC',now()) ON CONFLICT (id) DO NOTHING"#)
            .bind(user).bind(name).bind(format!("{user}@example.test"))
            .execute(pool).await.expect("user");
        ins(r#"INSERT INTO member (id, "organizationId", "userId", role, "createdAt") VALUES ($1,$2,$3,'member',now()) ON CONFLICT (id) DO NOTHING"#)
            .bind(format!("m-{user}")).bind(&fx.org).bind(user)
            .execute(pool).await.expect("member");
        ins(r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", role, "createdAt") VALUES ($1,$2,$3,$4,'member',now()) ON CONFLICT (id) DO NOTHING"#)
            .bind(format!("sm-{user}")).bind(&fx.space).bind(&fx.org).bind(user)
            .execute(pool).await.expect("space member");
    }
    ins(r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "updatedAt") VALUES ($1,$2,$3,'Helper','blue','shared',now()) ON CONFLICT (id) DO NOTHING"#)
        .bind(&fx.bot).bind(&fx.space).bind(&fx.user).execute(pool).await.expect("bot");
    ins(r#"INSERT INTO threads (id, "spaceId", "userId", "botId", "createdAt") VALUES ($1,$2,$3,$4,now()) ON CONFLICT (id) DO NOTHING"#)
        .bind(&fx.shared_thread).bind(&fx.space).bind(&fx.user).bind(&fx.bot)
        .execute(pool).await.expect("shared thread");
    ins(r#"INSERT INTO threads (id, "spaceId", "userId", "memberBotId", "memberUserId", "createdAt") VALUES ($1,$2,$3,$4,$5,now()) ON CONFLICT (id) DO NOTHING"#)
        .bind(&fx.own_private).bind(&fx.space).bind(&fx.user).bind(&fx.bot).bind(&fx.user)
        .execute(pool).await.expect("own private thread");
    ins(r#"INSERT INTO threads (id, "spaceId", "userId", "memberBotId", "memberUserId", "createdAt") VALUES ($1,$2,$3,$4,$5,now()) ON CONFLICT (id) DO NOTHING"#)
        .bind(&fx.other_private).bind(&fx.space).bind(&fx.user).bind(&fx.bot).bind(&fx.other)
        .execute(pool).await.expect("other private thread");
    ins(r#"INSERT INTO "session" (id, "userId", token, "expiresAt", "updatedAt") VALUES ($1,$2,$3, now() + interval '24 hours', now()) ON CONFLICT (id) DO NOTHING"#)
        .bind(&fx.session).bind(&fx.user).bind(format!("tok-{}", fx.session))
        .execute(pool).await.expect("session");
    fx
}

fn stream_state(
    pool: &PgPool,
    heartbeat_ms: u64,
    recheck_ms: u64,
    hold_ms: u64,
    spacing_ms: u64,
) -> NotificationsStreamState {
    NotificationsStreamState::with_parts(
        Arc::new(Realtime::new(pool.clone())),
        pool.clone(),
        Duration::from_millis(heartbeat_ms),
        Duration::from_millis(recheck_ms),
        Duration::from_millis(hold_ms),
        Duration::from_millis(spacing_ms),
    )
}

async fn open_stream(
    state: &NotificationsStreamState,
    actor: ActorContext,
    resolver: Option<ActorResolver>,
) -> (StatusCode, SseReader) {
    // Warm the listener (steady state): the first
    // subscriber triggers the connection and its catch-up;
    // later subscribers attach to a live connection.
    {
        let mut warm = state.realtime().subscribe("warmup-topic");
        let _ = tokio::time::timeout(Duration::from_secs(5), warm.recv()).await;
    }
    let mut app = router_with_state(state.clone()).layer(Extension(actor));
    if let Some(resolver) = resolver {
        app = app.layer(Extension(resolver));
    }
    let response = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/rpc/notifications/subscribe")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    (status, SseReader::new(response.into_body()))
}

/// Collect frames until `want` types are all seen or the
/// budget runs out; returns every frame seen.
async fn collect_until(
    reader: &mut SseReader,
    want: &HashSet<String>,
    budget: Duration,
) -> Vec<Value> {
    let deadline = std::time::Instant::now() + budget;
    let mut frames = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    while std::time::Instant::now() < deadline {
        let remaining = deadline - std::time::Instant::now();
        match reader
            .next_frame(remaining.min(Duration::from_millis(250)))
            .await
        {
            ReadResult::Frame(frame) => {
                if let Some(kind) = SseReader::type_of(&frame) {
                    seen.insert(kind);
                }
                frames.push(frame);
                if seen.is_superset(want) {
                    break;
                }
            }
            ReadResult::Closed => break,
            ReadResult::Timeout => {}
        }
    }
    frames
}

fn frame_types(frames: &[Value]) -> Vec<String> {
    frames.iter().filter_map(SseReader::type_of).collect()
}

const BASE_KINDS: [&str; 14] = [
    "computerUpdates",
    "browserRouting",
    "capabilities",
    "runs",
    "routines",
    "meetings",
    "artifacts",
    "board",
    "pins",
    "collections",
    "mail",
    "memory",
    "messagePins",
    "integrations",
];

/// Acceptance 6 (Z6, Z11): roster and organizations once,
/// every base kind once, none twice.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn first_frames_cover_roster_orgs_and_base_kinds_once() {
    let _meeting = EnvGuard::set("MEETING_PROVIDER", None);
    let _origins = EnvGuard::set("RAKAZO_CREDENTIAL_PROVIDER_ORIGINS", None);
    let pool = connect().await;
    let fx = setup(&pool, "first").await;
    let state = stream_state(&pool, 60_000, 60_000, 30_000, 10_000);
    let actor = actor_ctx(&fx.user, &fx.space, &fx.session, None);
    let (status, mut reader) = open_stream(&state, actor, None).await;
    assert_eq!(status, StatusCode::OK);
    let mut want: HashSet<String> = BASE_KINDS.iter().map(|kind| kind.to_string()).collect();
    want.insert("roster".to_owned());
    want.insert("organizations".to_owned());
    let frames = collect_until(&mut reader, &want, Duration::from_secs(5)).await;
    let types = frame_types(&frames);
    let counts: std::collections::HashMap<&String, usize> =
        types
            .iter()
            .fold(std::collections::HashMap::new(), |mut acc, kind| {
                *acc.entry(kind).or_default() += 1;
                acc
            });
    for kind in &want {
        // TS emits `memory` twice at open: the base scope and the
        // preferences scope both start from every kind, and both
        // pass `memory` (account.ts predicates).
        let expected = if kind == "memory" { 2 } else { 1 };
        assert_eq!(
            counts.get(kind),
            Some(&expected),
            "type {kind} {expected}x in {types:?}"
        );
    }
    assert!(
        !types.contains(&"heartbeat".to_owned()),
        "quiet stream, no heartbeat yet: {types:?}"
    );
    assert!(!types.contains(&"alert".to_owned()));
}

/// Acceptance 7 (Z12): the scope table and its gates.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn scope_table_and_gates() {
    let _meeting = EnvGuard::set("MEETING_PROVIDER", None);
    let _origins = EnvGuard::set("RAKAZO_CREDENTIAL_PROVIDER_ORIGINS", None);
    let pool = connect().await;
    let fx = setup(&pool, "scopes").await;
    let state = stream_state(&pool, 60_000, 60_000, 30_000, 10_000);
    let actor = actor_ctx(&fx.user, &fx.space, &fx.session, None);
    let (_status, mut reader) = open_stream(&state, actor, None).await;
    let mut want: HashSet<String> = BASE_KINDS.iter().map(|k| k.to_string()).collect();
    want.insert("roster".to_owned());
    want.insert("organizations".to_owned());
    let _initial = collect_until(&mut reader, &want, Duration::from_secs(5)).await;

    let next_type =
        async |reader: &mut SseReader| match reader.next_frame(Duration::from_millis(400)).await {
            ReadResult::Frame(frame) => SseReader::type_of(&frame),
            _ => None,
        };
    // Excluded kinds on the base scope: dropped.
    for kind in [
        "vault",
        "pages",
        "deploymentModel",
        "botTemplates",
        "preferences",
        "meetingCalendar",
        "nativeCalendar",
        "deviceWork",
    ] {
        publish(&pool, &format!("space-changes:{}", fx.space), kind)
            .await
            .unwrap();
    }
    // Unknown kind: ignored.
    publish(&pool, &format!("space-changes:{}", fx.space), "bogusKind")
        .await
        .unwrap();
    assert_eq!(
        next_type(&mut reader).await,
        None,
        "excluded and unknown kinds are dropped"
    );

    // Their own scopes pass.
    publish(&pool, &format!("space-changes:pages:{}", fx.user), "pages")
        .await
        .unwrap();
    assert_eq!(next_type(&mut reader).await.as_deref(), Some("pages"));
    publish(&pool, "space-changes:deployment:model", "botTemplates")
        .await
        .unwrap();
    assert_eq!(
        next_type(&mut reader).await.as_deref(),
        Some("botTemplates")
    );
    publish(&pool, "space-changes:deployment:model", "deploymentModel")
        .await
        .unwrap();
    assert_eq!(
        next_type(&mut reader).await.as_deref(),
        Some("deploymentModel")
    );
    publish(
        &pool,
        &format!("space-changes:preferences:{}", fx.user),
        "memory",
    )
    .await
    .unwrap();
    assert_eq!(next_type(&mut reader).await.as_deref(), Some("memory"));
    publish(
        &pool,
        &format!("space-changes:preferences:{}", fx.user),
        "preferences",
    )
    .await
    .unwrap();
    assert_eq!(next_type(&mut reader).await.as_deref(), Some("preferences"));

    // Meeting calendar gate off: nothing; on: passes.
    publish(
        &pool,
        &format!(
            "space-changes:meeting-calendar:{}",
            json!([fx.space, fx.user])
        ),
        "meetingCalendar",
    )
    .await
    .unwrap();
    assert_eq!(next_type(&mut reader).await, None, "meeting gate off");
    drop(reader);
    let _meeting_on = EnvGuard::set("MEETING_PROVIDER", Some("recall"));
    let actor = actor_ctx(&fx.user, &fx.space, &fx.session, None);
    let (_status, mut reader) = open_stream(&state, actor, None).await;
    let _initial = collect_until(&mut reader, &want, Duration::from_secs(5)).await;
    publish(
        &pool,
        &format!(
            "space-changes:meeting-calendar:{}",
            json!([fx.space, fx.user])
        ),
        "meetingCalendar",
    )
    .await
    .unwrap();
    assert_eq!(
        next_type(&mut reader).await.as_deref(),
        Some("meetingCalendar"),
        "meeting gate on"
    );

    // Native session gates the native calendar and device work.
    let native_scope = {
        let text = json!([fx.space, fx.user, fx.session]).to_string();
        use sha2::Digest;
        let digest = sha2::Sha256::digest(text.as_bytes());
        format!(
            "native-calendar:{}",
            digest
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        )
    };
    publish(
        &pool,
        &format!("space-changes:{native_scope}"),
        "nativeCalendar",
    )
    .await
    .unwrap();
    publish(
        &pool,
        &format!("space-changes:device-work:{}", fx.user),
        "deviceWork",
    )
    .await
    .unwrap();
    assert_eq!(
        next_type(&mut reader).await,
        None,
        "no native session, no native scopes"
    );
    drop(reader);
    let actor = actor_ctx(&fx.user, &fx.space, &fx.session, Some(&fx.session));
    let (_status, mut reader) = open_stream(&state, actor, None).await;
    let _initial = collect_until(&mut reader, &want, Duration::from_secs(5)).await;
    publish(
        &pool,
        &format!("space-changes:{native_scope}"),
        "nativeCalendar",
    )
    .await
    .unwrap();
    assert_eq!(
        next_type(&mut reader).await.as_deref(),
        Some("nativeCalendar")
    );
    publish(
        &pool,
        &format!("space-changes:device-work:{}", fx.user),
        "deviceWork",
    )
    .await
    .unwrap();
    assert_eq!(next_type(&mut reader).await.as_deref(), Some("deviceWork"));
    drop(reader);
    let (_status, mut reader) = open_stream(
        &state,
        actor_ctx(&fx.user, &fx.space, &fx.session, None),
        None,
    )
    .await;
    let _initial = collect_until(&mut reader, &want, Duration::from_secs(5)).await;

    // Vault gate: origins unset hides it; set passes.
    publish(&pool, &format!("space-changes:vault:{}", fx.user), "vault")
        .await
        .unwrap();
    assert_eq!(next_type(&mut reader).await, None, "vault gate off");
    drop(reader);
    let _vault_on = EnvGuard::set(
        "RAKAZO_CREDENTIAL_PROVIDER_ORIGINS",
        Some("https://vault.example"),
    );
    let actor = actor_ctx(&fx.user, &fx.space, &fx.session, None);
    let (_status, mut reader) = open_stream(&state, actor, None).await;
    let _initial = collect_until(&mut reader, &want, Duration::from_secs(5)).await;
    publish(&pool, &format!("space-changes:vault:{}", fx.user), "vault")
        .await
        .unwrap();
    assert_eq!(
        next_type(&mut reader).await.as_deref(),
        Some("vault"),
        "vault gate on"
    );
}

/// Acceptance 8 (Z8): alerts in this space pass, others and
/// broken payloads do not; a stopped reader keeps the newest 20.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn alerts_filter_and_newest_twenty() {
    let pool = connect().await;
    let fx = setup(&pool, "alerts").await;
    let state = stream_state(&pool, 60_000, 60_000, 30_000, 10_000);
    let actor = actor_ctx(&fx.user, &fx.space, &fx.session, None);
    let (_status, mut reader) = open_stream(&state, actor, None).await;
    let alert_json = |space: &str, title: &str| {
        json!({
            "kind": "completion", "title": title, "body": "b",
            "spaceId": space, "botId": fx.bot, "threadId": fx.shared_thread,
        })
        .to_string()
    };
    publish(
        &pool,
        &format!("chat-alerts:{}", fx.user),
        &alert_json(&fx.space, "first"),
    )
    .await
    .unwrap();
    // Drain until the alert frame arrives (initial frames first).
    let mut titles = Vec::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        match reader.next_frame(Duration::from_millis(500)).await {
            ReadResult::Frame(frame) if SseReader::type_of(&frame).as_deref() == Some("alert") => {
                titles.push(
                    frame
                        .get("alert")
                        .and_then(|alert| alert.get("title"))
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                );
                break;
            }
            ReadResult::Closed => panic!("stream closed early"),
            _ => {}
        }
    }
    assert_eq!(titles, vec!["first".to_owned()]);

    publish(
        &pool,
        &format!("chat-alerts:{}", fx.user),
        &alert_json("other-space", "wrong"),
    )
    .await
    .unwrap();
    publish(&pool, &format!("chat-alerts:{}", fx.user), "not json")
        .await
        .unwrap();
    publish(
        &pool,
        &format!("chat-alerts:{}", fx.user),
        &json!({ "kind": "bogus", "title": "x", "body": "y", "spaceId": fx.space, "botId": fx.bot, "threadId": fx.shared_thread }).to_string(),
    )
    .await
    .unwrap();
    // Other frame types may still be in flight (the roster
    // watch loads asynchronously), but no alert may leak.
    let leak_deadline = std::time::Instant::now() + Duration::from_millis(400);
    while std::time::Instant::now() < leak_deadline {
        match reader.next_frame(Duration::from_millis(100)).await {
            ReadResult::Frame(frame) => {
                assert_ne!(
                    SseReader::type_of(&frame).as_deref(),
                    Some("alert"),
                    "dropped alert leaked: {frame}"
                );
            }
            ReadResult::Closed => panic!("stream closed early"),
            ReadResult::Timeout => {}
        }
    }

    // 25 alerts while nobody reads: the newest 20 survive.
    for i in 1..=25 {
        publish(
            &pool,
            &format!("chat-alerts:{}", fx.user),
            &alert_json(&fx.space, &format!("a{i}")),
        )
        .await
        .unwrap();
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut got: Vec<String> = Vec::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while got.len() < 20 && std::time::Instant::now() < deadline {
        if let ReadResult::Frame(frame) = reader.next_frame(Duration::from_millis(500)).await
            && SseReader::type_of(&frame).as_deref() == Some("alert")
        {
            got.push(
                frame
                    .get("alert")
                    .and_then(|alert| alert.get("title"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
            );
        }
    }
    let expected: Vec<String> = (6..=25).map(|i| format!("a{i}")).collect();
    assert_eq!(got, expected);
}

/// Acceptance 9 (Z9): own private chats signal, another
/// member's do not; a joined Space joins the watch after the
/// next wake; a burst collapses to one signal per spacing.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn roster_following_rules() {
    let pool = connect().await;
    let fx = setup(&pool, "roster").await;
    let state = stream_state(&pool, 60_000, 60_000, 30_000, 100);
    let actor = actor_ctx(&fx.user, &fx.space, &fx.session, None);
    let (_status, mut reader) = open_stream(&state, actor, None).await;
    let mut want: HashSet<String> = BASE_KINDS.iter().map(|k| k.to_string()).collect();
    want.insert("roster".to_owned());
    want.insert("organizations".to_owned());
    let _initial = collect_until(&mut reader, &want, Duration::from_secs(5)).await;

    let next_roster = async |reader: &mut SseReader, budget: Duration| {
        let deadline = std::time::Instant::now() + budget;
        while std::time::Instant::now() < deadline {
            match reader.next_frame(Duration::from_millis(250)).await {
                ReadResult::Frame(frame) => {
                    if SseReader::type_of(&frame).as_deref() == Some("roster") {
                        return true;
                    }
                }
                ReadResult::Closed => return false,
                ReadResult::Timeout => {}
            }
        }
        false
    };

    publish(&pool, &format!("thread:{}", fx.own_private), "{}")
        .await
        .unwrap();
    assert!(
        next_roster(&mut reader, Duration::from_secs(3)).await,
        "own private chat signals"
    );

    publish(&pool, &format!("thread:{}", fx.other_private), "{}")
        .await
        .unwrap();
    assert!(
        !next_roster(&mut reader, Duration::from_millis(400)).await,
        "another member's private chat does not"
    );

    // Join a new Space; the next wake re-reads the scope.
    let space2 = format!("space2_{}", fx.space);
    sqlx::query(
        r#"INSERT INTO spaces (id, "organizationId", name, "createdAt")
           VALUES ($1,$2,'Second',now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&space2)
    .bind(&fx.org)
    .execute(&pool)
    .await
    .expect("second space");
    sqlx::query(
        r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", role, "createdAt")
           VALUES ($1,$2,$3,$4,'member',now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(format!("sm2-{}", fx.user))
    .bind(&space2)
    .bind(&fx.org)
    .bind(&fx.user)
    .execute(&pool)
    .await
    .expect("join second space");
    publish(&pool, &format!("roster-user:{}", fx.user), "")
        .await
        .unwrap();
    assert!(
        next_roster(&mut reader, Duration::from_secs(3)).await,
        "wake re-reads the scope"
    );
    tokio::time::sleep(Duration::from_millis(150)).await;
    publish(&pool, &format!("roster-space:{space2}"), "")
        .await
        .unwrap();
    assert!(
        next_roster(&mut reader, Duration::from_secs(3)).await,
        "joined Space is watched"
    );

    // Burst: 50 wakes collapse to spaced signals.
    let mut roster_at: Vec<std::time::Instant> = Vec::new();
    let burst_start = std::time::Instant::now();
    for _ in 0..50 {
        publish(&pool, &format!("thread:{}", fx.shared_thread), "{}")
            .await
            .unwrap();
    }
    let deadline = burst_start + Duration::from_millis(450);
    while std::time::Instant::now() < deadline {
        match reader.next_frame(Duration::from_millis(100)).await {
            ReadResult::Frame(frame) => {
                if SseReader::type_of(&frame).as_deref() == Some("roster") {
                    roster_at.push(std::time::Instant::now());
                }
            }
            ReadResult::Closed => panic!("stream closed during burst"),
            ReadResult::Timeout => {}
        }
    }
    assert!(!roster_at.is_empty(), "burst produced a signal");
    assert!(
        roster_at.len() <= 4,
        "burst collapsed: {} signals",
        roster_at.len()
    );
    for pair in roster_at.windows(2) {
        assert!(
            pair[1] - pair[0] >= Duration::from_millis(80),
            "signals spaced by the roster spacing"
        );
    }
}

/// Acceptance 10 (Z7): a revoked session ends the stream at
/// the next recheck.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn revoked_session_ends_stream() {
    let pool = connect().await;
    let fx = setup(&pool, "revoke").await;
    let allowed = Arc::new(AtomicBool::new(true));
    let actor = actor_ctx(&fx.user, &fx.space, &fx.session, None);
    let resolver_actor = actor.clone();
    let flag = Arc::clone(&allowed);
    let resolver = ActorResolver::from_fn(move |_shape| {
        let flag = Arc::clone(&flag);
        let actor = resolver_actor.clone();
        async move { Ok(flag.load(Ordering::SeqCst).then_some(actor)) }
    });
    let state = stream_state(&pool, 60_000, 100, 30_000, 10_000);
    let (_status, mut reader) = open_stream(&state, actor, Some(resolver)).await;
    // One frame proves the stream flows.
    match reader.next_frame(Duration::from_secs(3)).await {
        ReadResult::Frame(_) => {}
        other => panic!("expected a first frame, got {other:?}"),
    }
    allowed.store(false, Ordering::SeqCst);
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    let mut closed = false;
    while std::time::Instant::now() < deadline {
        match reader.next_frame(Duration::from_millis(250)).await {
            ReadResult::Closed => {
                closed = true;
                break;
            }
            ReadResult::Frame(_) | ReadResult::Timeout => {}
        }
    }
    assert!(closed, "stream ended after revocation");
}

/// Acceptance 11 (Z13): a roster read failing at the start
/// holds for the failure window (alerts still pass), then
/// the stream ends.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn roster_failure_holds_then_ends() {
    let pool = connect().await;
    let fx = setup(&pool, "hold").await;
    let broken = PgPoolOptions::new()
        .max_connections(2)
        .acquire_timeout(Duration::from_millis(200))
        .connect_lazy("postgres://postgres:postgres@127.0.0.1:1/rakazo_test")
        .expect("broken pool");
    let state = NotificationsStreamState::with_parts(
        Arc::new(Realtime::new(pool.clone())),
        broken,
        Duration::from_secs(60),
        Duration::from_secs(60),
        Duration::from_millis(300),
        Duration::from_millis(100),
    );
    let actor = actor_ctx(&fx.user, &fx.space, &fx.session, None);
    let (_status, mut reader) = open_stream(&state, actor, None).await;
    publish(
        &pool,
        &format!("chat-alerts:{}", fx.user),
        &json!({
            "kind": "failure", "title": "during hold", "body": "b",
            "spaceId": fx.space, "botId": fx.bot, "threadId": fx.shared_thread,
        })
        .to_string(),
    )
    .await
    .unwrap();
    let mut saw_alert = false;
    let mut closed = false;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        match reader.next_frame(Duration::from_millis(250)).await {
            ReadResult::Frame(frame) => {
                if SseReader::type_of(&frame).as_deref() == Some("alert") {
                    saw_alert = true;
                }
            }
            ReadResult::Closed => {
                closed = true;
                break;
            }
            ReadResult::Timeout => {}
        }
    }
    assert!(saw_alert, "alerts flowed during the hold");
    assert!(closed, "stream ended after the hold");
}
