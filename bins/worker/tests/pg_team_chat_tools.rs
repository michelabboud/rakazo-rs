//! MSG-17 acceptance: the bot's team-chat tools
//! (broadcast, message link, delete) through the
//! executor, against a fake Slack transport.
//!
//! Broadcasts are single-part here by construction:
//! the tool caps the message at the Slack split limit
//! (12,000 UTF-16 units), so multi-part broadcasts
//! cannot arise through the production descriptor (as
//! in TS). Multi-part replies are seeded as rows for
//! the delete and link paths.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rakazo_adapters::messaging_registry::MessagingRegistry;
use rakazo_adapters::messaging_rest::{MessagingMountOptions, RequestSpec};
use rakazo_adapters::messaging_send::PlatformSender;
use rakazo_adapters::messaging_send::http::{
    HttpFuture, MultipartRequest, PlatformHttp, RawRequest, RawResponse,
};
use rakazo_adapters::types::AbortSignal;
use rakazo_core::messaging_connections::MessagingConnections;
use rakazo_db::PgJobQueue;
use rakazo_db::messaging_connections::PgMessagingConnections;
use rakazo_db::team_chat::{NewTeamMessage, TeamChatRepository};
use rakazo_worker::run_tools::context::{
    RunLease, RunScope, RunSource, RunToolContext, RunToolScope, ToolDeps,
};
use rakazo_worker::run_tools::execute::{NoPersonGate, RunToolExecutor};
use rakazo_worker::run_tools::occurrence::Occurrences;
use rakazo_worker::run_tools::registry::{Registry, ToolRegistrar};
use rakazo_worker::run_tools::team_chat;
use serde_json::{Value, json};
use sqlx::{PgPool, postgres::PgPoolOptions};

#[derive(Clone, Copy, PartialEq)]
enum PostMode {
    Permanent,
    Transient,
    Hang,
}

#[derive(Default)]
struct FakeState {
    calls: Vec<(String, Value)>,
    post_mode: Option<PostMode>,
    delete_ok_before_fail: Option<usize>,
    deletes_done: usize,
    link_mode: u8,
    ts_counter: u64,
}

struct FakeSlack {
    state: Arc<Mutex<FakeState>>,
}

impl PlatformHttp for FakeSlack {
    fn execute_spec<'a>(
        &'a self,
        spec: &'a RequestSpec,
        _timeout: Duration,
    ) -> HttpFuture<'a, Result<RawResponse, String>> {
        let state = Arc::clone(&self.state);
        let url = spec.url.clone();
        let body = spec.body.clone();
        Box::pin(async move {
            let method = url.rsplit('/').next().unwrap_or("").to_owned();
            let (mode, delay) = {
                let mut guard = state.lock().unwrap();
                guard.calls.push((method.clone(), body.clone()));
                let mode = if method == "chat.postMessage" {
                    guard.post_mode
                } else {
                    None
                };
                let delay = if mode == Some(PostMode::Hang) {
                    Duration::from_secs(30)
                } else {
                    Duration::ZERO
                };
                (mode, delay)
            };
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            let answer: Value = match method.as_str() {
                "chat.postMessage" => match mode {
                    Some(PostMode::Permanent) => {
                        json!({ "ok": false, "error": "channel_not_found" })
                    }
                    Some(PostMode::Transient) | Some(PostMode::Hang) => {
                        json!({ "ok": false, "error": "ratelimited" })
                    }
                    _ => {
                        let mut guard = state.lock().unwrap();
                        guard.ts_counter += 1;
                        json!({
                            "ok": true,
                            "ts": format!("1702.{}", guard.ts_counter),
                            "channel": "C1",
                        })
                    }
                },
                "chat.delete" => {
                    let mut guard = state.lock().unwrap();
                    guard.deletes_done += 1;
                    let fail = guard
                        .delete_ok_before_fail
                        .is_some_and(|limit| guard.deletes_done > limit);
                    if fail {
                        json!({ "ok": false, "error": "ratelimited" })
                    } else {
                        json!({ "ok": true })
                    }
                }
                "chat.getPermalink" => {
                    let mode = state.lock().unwrap().link_mode;
                    match mode {
                        1 => json!({ "ok": false, "error": "message_not_found" }),
                        2 => json!({ "ok": false, "error": "ratelimited" }),
                        _ => json!({
                            "ok": true,
                            "permalink": "https://example.slack.test/archives/C1/p1702",
                        }),
                    }
                }
                _ => json!({ "ok": true, "ts": "1702.9", "channel": "C1" }),
            };
            Ok(RawResponse {
                status: 200,
                retry_after: None,
                body: answer,
            })
        })
    }
    fn execute_multipart<'a>(
        &'a self,
        _request: &'a MultipartRequest,
        _timeout: Duration,
    ) -> HttpFuture<'a, Result<RawResponse, String>> {
        Box::pin(async move {
            Ok(RawResponse {
                status: 200,
                retry_after: None,
                body: json!({ "ok": true }),
            })
        })
    }
    fn execute_raw<'a>(
        &'a self,
        _request: &'a RawRequest,
        _timeout: Duration,
    ) -> HttpFuture<'a, Result<RawResponse, String>> {
        Box::pin(async move {
            Ok(RawResponse {
                status: 200,
                retry_after: None,
                body: json!({ "ok": true }),
            })
        })
    }
}

fn sender_for(pool: &PgPool, fake: Arc<FakeSlack>) -> Arc<PlatformSender> {
    let source: std::collections::BTreeMap<String, String> = [
        ("SLACK_BOT_TOKEN", "xoxb-test"),
        ("SLACK_SIGNING_SECRET", "test-secret"),
    ]
    .iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    let store: Arc<dyn MessagingConnections> =
        Arc::new(PgMessagingConnections::new(pool.clone(), "test-key".into()));
    let registry =
        Arc::new(MessagingRegistry::new(&source, MessagingMountOptions::default(), store).unwrap());
    Arc::new(PlatformSender::new(registry, fake))
}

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

#[derive(Clone)]
struct SetupKnobs {
    provider: &'static str,
    conversation_key: &'static str,
    conversation_id: &'static str,
    waking_kind: &'static str,
    sender_id: &'static str,
    sender_is_bot: bool,
    batch_context: Option<&'static str>,
    reply_thread: Option<&'static str>,
    trigger: &'static str,
    with_source: bool,
    channel_marker: bool,
    event_ts: String,
}

fn base_knobs() -> SetupKnobs {
    SetupKnobs {
        provider: "slack",
        conversation_key: "C1",
        conversation_id: "slack:C1",
        waking_kind: "mention",
        sender_id: "U1",
        sender_is_bot: false,
        batch_context: None,
        reply_thread: Some("1700.5"),
        trigger: "messaging",
        with_source: true,
        channel_marker: false,
        event_ts: "1700.5".to_owned(),
    }
}

struct Fx {
    space: String,
    owner: String,
    other: String,
    bot: String,
    conv_db: String,
    thread: String,
    ext_id: String,
    thread_message_id: String,
    run_id: String,
    task_id: String,
    source_id: String,
}

/// Seeds a space, bot, conversation, waking external
/// message and its run the way MSG-14's claim leaves
/// them.
async fn setup(pool: &PgPool, tag: &str, knobs: &SetupKnobs) -> Fx {
    let run = uniq(tag);
    let space = format!("space_{run}");
    let owner = format!("user_owner_{run}");
    let other = format!("user_other_{run}");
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
    for (user, name) in [(&owner, "Owner"), (&other, "Other")] {
        sqlx::query(
            r#"INSERT INTO "user" (id, name, email, timezone, "updatedAt")
               VALUES ($1,$2,$3,'UTC',now()) ON CONFLICT (id) DO NOTHING"#,
        )
        .bind(user)
        .bind(name)
        .bind(format!("{user}@example.invalid"))
        .execute(pool)
        .await
        .expect("user");
        let member = uniq("mem");
        sqlx::query(
            r#"INSERT INTO "member" (id, "organizationId", "userId", role, "createdAt")
               VALUES ($1,$2,$3,'member',now()) ON CONFLICT (id) DO NOTHING"#,
        )
        .bind(&member)
        .bind(&space)
        .bind(user)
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
        .bind(user)
        .execute(pool)
        .await
        .expect("space member");
    }
    sqlx::query(
        r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "updatedAt")
           VALUES ($1,$2,$3,'Bot','blue','shared',now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&bot)
    .bind(&space)
    .bind(&owner)
    .execute(pool)
    .await
    .expect("bot");
    let repo = TeamChatRepository::new(pool.clone());
    let workspace = format!("W-{run}");
    let conversation = repo
        .upsert_conversation(&rakazo_db::team_chat::UpsertConversation {
            provider: knobs.provider,
            workspace_id: &workspace,
            conversation_key: knobs.conversation_key,
            conversation_id: knobs.conversation_id,
            display_name: Some("general"),
            participant_names: &[],
            space_id: space.clone(),
            user_id: owner.clone(),
            bot_id: bot.clone(),
        })
        .await
        .expect("conversation");
    let thread = conversation.thread_id.clone().expect("thread");
    let external = repo
        .record(
            &conversation.id,
            &NewTeamMessage {
                event_id: &knobs.event_ts,
                kind: knobs.waking_kind,
                sender_id: knobs.sender_id,
                sender_name: "Ann",
                sender_is_bot: knobs.sender_is_bot,
                content: "@bot hello",
                reply_thread_id: knobs.reply_thread,
            },
            "received",
        )
        .await
        .expect("external");
    repo.mirror_transcript(&external, &conversation, None)
        .await
        .expect("mirror");
    let external = repo
        .load_message_row(&external.id)
        .await
        .expect("load external")
        .expect("external row");
    if let Some(batch) = knobs.batch_context {
        sqlx::query(r#"UPDATE external_messages SET "batchContext" = $2 WHERE id = $1"#)
            .bind(&external.id)
            .bind(batch)
            .execute(pool)
            .await
            .expect("batch");
    }
    let thread_message_id = external
        .thread_message_id
        .clone()
        .expect("mirrored thread message");
    if knobs.channel_marker {
        sqlx::query(r#"UPDATE messages SET blocks = $2 WHERE id = $1"#)
            .bind(&thread_message_id)
            .bind(json!([
                {"kind": "channel_message", "channelId": knobs.conversation_key, "text": "@bot hello"},
                {"kind": "text", "text": "@bot hello"},
            ]))
            .execute(pool)
            .await
            .expect("marker blocks");
    }
    let task_id = format!("task_{run}");
    sqlx::query(
        r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "updatedAt")
           VALUES ($1,$2,$3,$4,$5,'p','running',now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&task_id)
    .bind(&space)
    .bind(&bot)
    .bind(&thread)
    .bind(&owner)
    .execute(pool)
    .await
    .expect("task");
    let run_id = format!("run_{run}");
    let source_id = if knobs.with_source {
        thread_message_id.clone()
    } else {
        String::new()
    };
    sqlx::query(
        r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId",
             status, trigger, "sourceMessageId", "leaseOwner", "leaseFence", "updatedAt")
           VALUES ($1,$2,$3,$4,$5,$6,'running',$7,$8,'worker-test',7,now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&run_id)
    .bind(&space)
    .bind(&bot)
    .bind(&thread)
    .bind(&task_id)
    .bind(&owner)
    .bind(knobs.trigger)
    .bind(if knobs.with_source {
        Some(thread_message_id.as_str())
    } else {
        None
    })
    .execute(pool)
    .await
    .expect("run");
    sqlx::query(
        r#"INSERT INTO attempts (id, "runId", fence, status, "startedAt")
           VALUES ($1,$2,7,'running',now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(format!("attempt_{run_id}"))
    .bind(&run_id)
    .execute(pool)
    .await
    .expect("attempt");
    sqlx::query(
        r#"INSERT INTO rakazo_runs (run_id, bot_id, thread_id, prompt, status, status_history, task_id, space_id, user_id, created_at, updated_at, trigger)
           VALUES ($1,$2,$3,'work','running','["running"]'::jsonb,$4,$5,$6,now(),now(),$7)
           ON CONFLICT (run_id) DO NOTHING"#,
    )
    .bind(&run_id)
    .bind(&bot)
    .bind(&thread)
    .bind(&task_id)
    .bind(&space)
    .bind(&owner)
    .bind(knobs.trigger)
    .execute(pool)
    .await
    .expect("rakazo run");
    sqlx::query(r#"UPDATE external_messages SET status = 'running', "runId" = $2 WHERE id = $1"#)
        .bind(&external.id)
        .bind(&run_id)
        .execute(pool)
        .await
        .expect("claim");
    Fx {
        space,
        owner,
        other,
        bot,
        conv_db: conversation.id,
        thread,
        ext_id: external.id,
        thread_message_id,
        run_id,
        task_id,
        source_id,
    }
}

/// Seeds one sent team post row, `age_secs` old.
async fn add_post(
    pool: &PgPool,
    id: &str,
    key: &str,
    thread_id: &str,
    handle: &str,
    source_message_id: Option<&str>,
    age_secs: i64,
) {
    sqlx::query(
        r#"INSERT INTO messaging_outbound
             (id, "idempotencyKey", kind, "threadId", body, status,
              "providerHandle", "sourceMessageId", "createdAt", "updatedAt")
           VALUES ($1,$2,'team',$3,'post','sent',$4,$5, now() - make_interval(secs => $6), now() - make_interval(secs => $6))"#,
    )
    .bind(id)
    .bind(key)
    .bind(thread_id)
    .bind(handle)
    .bind(source_message_id)
    .bind(age_secs as f64)
    .execute(pool)
    .await
    .expect("post row");
}

async fn post_handle(pool: &PgPool, id: &str) -> Option<String> {
    sqlx::query_scalar::<_, Option<String>>(
        r#"SELECT "providerHandle" FROM messaging_outbound WHERE id = $1"#,
    )
    .bind(id)
    .fetch_optional(pool)
    .await
    .expect("post row read")
    .flatten()
}

async fn effect_count(pool: &PgPool, run_id: &str) -> i64 {
    sqlx::query_scalar::<_, i64>(r#"SELECT count(*) FROM external_effects WHERE "runId" = $1"#)
        .bind(run_id)
        .fetch_one(pool)
        .await
        .expect("effect count")
}

#[derive(Clone)]
struct Knobs {
    trigger: String,
    user_id: String,
    source_message_id: Option<String>,
    flags: (bool, bool, bool),
}

fn default_knobs(fx: &Fx) -> Knobs {
    Knobs {
        trigger: "messaging".to_owned(),
        user_id: fx.owner.clone(),
        source_message_id: Some(fx.source_id.clone()),
        flags: (true, true, true),
    }
}

async fn make_executor(
    pool: &PgPool,
    fx: &Fx,
    fake: Arc<FakeSlack>,
    knobs: &Knobs,
) -> (Arc<RunToolExecutor>, Arc<RunToolContext>) {
    let sender = sender_for(pool, fake);
    let deps = ToolDeps::from_pool(pool.clone(), None).with_messaging_sender(Some(sender));
    let mut registrar = ToolRegistrar::default();
    team_chat::register(&mut registrar, &deps);
    let (team_chat_broadcast, team_chat_links, team_chat_delete) = knobs.flags;
    let scope = RunToolScope {
        run: RunScope {
            run_id: fx.run_id.clone(),
            task_id: Some(fx.task_id.clone()),
            attempt_id: Some(format!("attempt_{}", fx.run_id)),
            space_id: fx.space.clone(),
            organization_id: fx.space.clone(),
            bot_id: fx.bot.clone(),
            bot_name: "Bot".to_owned(),
            bot_owner_id: fx.owner.clone(),
            user_id: knobs.user_id.clone(),
            thread_id: fx.thread.clone(),
            group_id: None,
            private_member_id: None,
            trigger: knobs.trigger.clone(),
            routine_id: None,
            source_message_id: knobs.source_message_id.clone(),
            client_nonce: None,
            timezone: None,
        },
        source: if knobs.trigger == "messaging" {
            RunSource::Outside
        } else {
            RunSource::OwnerStarted
        },
        lease: Some(RunLease {
            owner: "worker-test".to_owned(),
            fence: 7,
            copy_fence: 1,
        }),
        disabled_tools: Default::default(),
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
        phone_read_enabled: false,
        phone_place_enabled: false,
        computer_off: false,
        model_sees_images: false,
        graphical_tools_allowed: false,
        in_computer_mode: false,
        page_browser_allowed: false,
        team_chat_broadcast,
        team_chat_links,
        team_chat_delete,
        email_inbox: false, email_send: false, email_claim: false,
    };
    let ctx = Arc::new(RunToolContext::new(
        deps,
        scope,
        AbortSignal::new(),
        BTreeSet::new(),
    ));
    let registry = Registry::build(registrar, Arc::clone(&ctx))
        .await
        .expect("registry builds");
    ctx.set_offered(registry.offered.clone());
    let executor = Arc::new(RunToolExecutor::new(
        ctx.clone(),
        Arc::new(registry),
        Arc::new(Occurrences::new()),
        Arc::new(NoPersonGate),
    ));
    (executor, ctx)
}

async fn invoke(executor: &Arc<RunToolExecutor>, name: &str, args: Value) -> Value {
    invoke_as(executor, name, args, &format!("exec-{}", uniq("c"))).await
}

async fn invoke_as(
    executor: &Arc<RunToolExecutor>,
    name: &str,
    args: Value,
    execution_id: &str,
) -> Value {
    let callback = executor.callback();
    callback(name.to_owned(), args, execution_id.to_owned(), None, None)
        .await
        .expect("tool callback")
}

fn fake_calls(fake: &FakeSlack) -> Vec<(String, Value)> {
    fake.state.lock().unwrap().calls.clone()
}

async fn offer_flags_for(pool: &PgPool, fx: &Fx) -> (bool, bool, bool) {
    let mut conn = pool.acquire().await.expect("conn");
    team_chat::offer_flags(
        &mut conn,
        &team_chat::OfferInput {
            thread_id: &fx.thread,
            space_id: &fx.space,
            bot_id: &fx.bot,
            run_id: &fx.run_id,
        },
    )
    .await
    .expect("offer flags")
}

fn fresh_fake() -> Arc<FakeSlack> {
    Arc::new(FakeSlack {
        state: Arc::new(Mutex::new(FakeState::default())),
    })
}

/// Acceptance 1 (C2): the offer table — mention in a
/// thread, mention in the channel, ambient, another
/// bot's message, a background run, Telegram.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn offer_table() {
    let pool = connect().await;
    // Mention in a thread: all three.
    let fx = setup(&pool, "offer1", &base_knobs()).await;
    assert_eq!(offer_flags_for(&pool, &fx).await, (true, true, true));
    // Mention in the channel (no reply thread): no broadcast.
    let mut knobs = base_knobs();
    knobs.reply_thread = None;
    knobs.event_ts = "1700.6".to_owned();
    let fx = setup(&pool, "offer2", &knobs).await;
    assert_eq!(offer_flags_for(&pool, &fx).await, (false, true, true));
    // Ambient: no broadcast.
    let mut knobs = base_knobs();
    knobs.waking_kind = "ambient";
    knobs.event_ts = "1700.7".to_owned();
    let fx = setup(&pool, "offer3", &knobs).await;
    assert_eq!(offer_flags_for(&pool, &fx).await, (false, true, true));
    // Another bot's message: no broadcast.
    let mut knobs = base_knobs();
    knobs.sender_is_bot = true;
    knobs.event_ts = "1700.8".to_owned();
    let fx = setup(&pool, "offer4", &knobs).await;
    assert_eq!(offer_flags_for(&pool, &fx).await, (false, true, true));
    // Telegram: nothing.
    let mut knobs = base_knobs();
    knobs.provider = "telegram";
    knobs.conversation_key = "77";
    knobs.conversation_id = "telegram:77";
    knobs.event_ts = "1700.9".to_owned();
    let fx = setup(&pool, "offer5", &knobs).await;
    assert_eq!(offer_flags_for(&pool, &fx).await, (false, false, false));
    // Background run: broadcast and delete hidden at
    // offer time, the link stays.
    let fx = setup(&pool, "offer6", &base_knobs()).await;
    let fake = fresh_fake();
    let mut knobs = default_knobs(&fx);
    knobs.trigger = "tickets".to_owned();
    let (executor, _ctx) = make_executor(&pool, &fx, fake, &knobs).await;
    let offered = executor.catalog();
    let names: Vec<&str> = offered.iter().map(|tool| tool.name.as_str()).collect();
    assert!(names.contains(&"get_team_chat_message_link"), "{names:?}");
    assert!(!names.contains(&"broadcast_team_chat_reply"), "{names:?}");
    assert!(!names.contains(&"delete_team_chat_message"), "{names:?}");
}

/// Acceptance 2 (C5-C7): a broadcast posts with the
/// channel flag, records its row under the broadcast
/// key, and answers with the row id and a permalink. A
/// repeat of the same call replays without resending.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn broadcast_posts_once_with_channel_flag() {
    let pool = connect().await;
    let fx = setup(&pool, "bcast1", &base_knobs()).await;
    let fake = fresh_fake();
    let (executor, _ctx) = make_executor(&pool, &fx, Arc::clone(&fake), &default_knobs(&fx)).await;
    let answer = invoke(
        &executor,
        "broadcast_team_chat_reply",
        json!({ "message": "Here is the update for the channel." }),
    )
    .await;
    assert_eq!(answer["ok"], true, "{answer}");
    let message_id = answer["message_id"]
        .as_str()
        .expect("message_id")
        .to_owned();
    assert!(
        answer["permalink"]
            .as_str()
            .is_some_and(|p| p.contains("example.slack.test")),
        "permalink: {answer}"
    );
    let calls = fake_calls(&fake);
    let posts: Vec<&Value> = calls
        .iter()
        .filter(|(method, _)| method == "chat.postMessage")
        .map(|(_, body)| body)
        .collect();
    assert_eq!(posts.len(), 1, "{posts:?}");
    assert_eq!(posts[0]["reply_broadcast"], true, "channel flag");
    assert_eq!(posts[0]["thread_ts"], "1700.5");
    assert_eq!(posts[0]["channel"], "C1");
    let row: Option<String> =
        sqlx::query_scalar(r#"SELECT "idempotencyKey" FROM messaging_outbound WHERE id = $1"#)
            .bind(&message_id)
            .fetch_optional(&pool)
            .await
            .unwrap();
    let key = row.expect("row recorded");
    assert!(
        key.starts_with(&format!(
            "team-chat-broadcast:{}:{}:",
            fx.conv_db, fx.run_id
        )),
        "key: {key}"
    );
    let handle: Option<String> = post_handle(&pool, &message_id).await;
    assert_eq!(handle.as_deref(), Some("1702.1"));
    // MSG-16 A5 reads this row: a sent broadcast for
    // this conversation and run exists.
    let sent: i64 = sqlx::query_scalar(
        r#"SELECT count(*) FROM messaging_outbound
           WHERE starts_with("idempotencyKey", $1) AND status = 'sent'
             AND "providerHandle" IS NOT NULL AND "providerHandle" <> ''"#,
    )
    .bind(format!("team-chat-broadcast:{}:{}:", fx.conv_db, fx.run_id))
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(sent, 1);
    // Repeat in a fresh executor (same run, same args):
    // the stored answer replays, nothing resends.
    let (executor2, _ctx2) =
        make_executor(&pool, &fx, Arc::clone(&fake), &default_knobs(&fx)).await;
    let again = invoke(
        &executor2,
        "broadcast_team_chat_reply",
        json!({ "message": "Here is the update for the channel." }),
    )
    .await;
    assert_eq!(again["message_id"], answer["message_id"], "{again}");
    let posts_now = fake_calls(&fake)
        .iter()
        .filter(|(method, _)| method == "chat.postMessage")
        .count();
    assert_eq!(posts_now, 1, "no resend on repeat");
}

/// Acceptance 4/5 (C4, C6, C8): a refused first part
/// stores the rejection, a transient one the uncertain
/// answer; a secret is stripped before sending and a
/// secret-only message posts the redaction marker.
/// (TS replaces secrets with `[redacted]`; the plan
/// text says otherwise, TS wins.)
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn broadcast_failure_modes_and_secrets() {
    let pool = connect().await;
    let fx = setup(&pool, "bcast2", &base_knobs()).await;
    // Permanent refusal.
    let fake = fresh_fake();
    fake.state.lock().unwrap().post_mode = Some(PostMode::Permanent);
    let (executor, _ctx) = make_executor(&pool, &fx, Arc::clone(&fake), &default_knobs(&fx)).await;
    let answer = invoke(
        &executor,
        "broadcast_team_chat_reply",
        json!({ "message": "share this" }),
    )
    .await;
    assert_eq!(
        answer,
        json!({ "error": "The chat app rejected sharing that reply." }),
        "{answer}"
    );
    // Transient failure: uncertain.
    let fake = fresh_fake();
    fake.state.lock().unwrap().post_mode = Some(PostMode::Transient);
    let (executor, _ctx) = make_executor(&pool, &fx, Arc::clone(&fake), &default_knobs(&fx)).await;
    let answer = invoke(
        &executor,
        "broadcast_team_chat_reply",
        json!({ "message": "share this too" }),
    )
    .await;
    assert_eq!(answer["uncertain"], true, "{answer}");
    assert_eq!(
        answer["error"],
        "Could not confirm whether the reply was shared to the channel. Check the channel before trying again."
    );
    // A secret in the text is replaced before sending
    // (TS `redactSecrets`): the marker goes out, never
    // the value. A secret-only message therefore posts
    // the marker, exactly as TS does.
    let fake = fresh_fake();
    let (executor, ctx) = make_executor(&pool, &fx, Arc::clone(&fake), &default_knobs(&fx)).await;
    ctx.add_secrets(["hunter2-secret".to_owned()]);
    let answer = invoke(
        &executor,
        "broadcast_team_chat_reply",
        json!({ "message": "the code is hunter2-secret ok" }),
    )
    .await;
    assert_eq!(answer["ok"], true, "{answer}");
    let answer = invoke(
        &executor,
        "broadcast_team_chat_reply",
        json!({ "message": "hunter2-secret" }),
    )
    .await;
    assert_eq!(answer["ok"], true, "{answer}");
    let bodies: Vec<Value> = fake_calls(&fake)
        .iter()
        .filter(|(method, _)| method == "chat.postMessage")
        .map(|(_, body)| body["markdown_text"].clone())
        .collect();
    assert_eq!(
        bodies,
        vec![json!("the code is [redacted] ok"), json!("[redacted]")],
        "{bodies:?}"
    );
    // Only whitespace: refused before any claim or send.
    let before_effects = effect_count(&pool, &fx.run_id).await;
    let fake2 = fresh_fake();
    let (executor, _ctx) = make_executor(&pool, &fx, Arc::clone(&fake2), &default_knobs(&fx)).await;
    let answer = invoke(
        &executor,
        "broadcast_team_chat_reply",
        json!({ "message": "   " }),
    )
    .await;
    // The schema refuses the blank message before the
    // handler; either way no send happens.
    assert_eq!(
        answer,
        json!({ "error": "message is required." }),
        "{answer}"
    );
    assert!(fake_calls(&fake2).is_empty(), "nothing sent");
    assert_eq!(effect_count(&pool, &fx.run_id).await, before_effects);
}

/// Acceptance 4 (C4): the scope and source refusals
/// come before the claim (no effect row).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn broadcast_gate_refusals() {
    let pool = connect().await;
    // Ambient waking: only a reply in a thread can be shared.
    let mut knobs = base_knobs();
    knobs.waking_kind = "ambient";
    knobs.event_ts = "1700.21".to_owned();
    let fx = setup(&pool, "bgate1", &knobs).await;
    let fake = fresh_fake();
    let (executor, _ctx) = make_executor(&pool, &fx, Arc::clone(&fake), &default_knobs(&fx)).await;
    let answer = invoke(
        &executor,
        "broadcast_team_chat_reply",
        json!({ "message": "share" }),
    )
    .await;
    assert_eq!(
        answer,
        json!({ "error": "Only a reply to a message in a team chat thread can be shared." }),
        "{answer}"
    );
    assert_eq!(effect_count(&pool, &fx.run_id).await, 0);
    assert!(fake_calls(&fake).is_empty());
    // No source message on the run.
    let fx = setup(&pool, "bgate2", &base_knobs()).await;
    let fake = fresh_fake();
    let mut run_knobs = default_knobs(&fx);
    run_knobs.source_message_id = None;
    let (executor, _ctx) = make_executor(&pool, &fx, Arc::clone(&fake), &run_knobs).await;
    let answer = invoke(
        &executor,
        "broadcast_team_chat_reply",
        json!({ "message": "share" }),
    )
    .await;
    assert_eq!(
        answer,
        json!({ "error": "This run has no message to reply to." }),
        "{answer}"
    );
    assert_eq!(effect_count(&pool, &fx.run_id).await, 0);
    assert!(fake_calls(&fake).is_empty());
}

/// Acceptance 6 (C11, C12): link targets — waking, by
/// received id, by its copy's id, by an own post (row
/// id and by source message), and foreign not found.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn link_targets() {
    let pool = connect().await;
    let fx = setup(&pool, "link1", &base_knobs()).await;
    let fake = fresh_fake();
    let (executor, _ctx) = make_executor(&pool, &fx, Arc::clone(&fake), &default_knobs(&fx)).await;
    let link = |executor: &Arc<RunToolExecutor>, args: Value| {
        let executor = Arc::clone(executor);
        async move { invoke(&executor, "get_team_chat_message_link", args).await }
    };
    // No id: the waking message (thread 1700.5).
    let answer = link(&executor, json!({})).await;
    assert_eq!(answer["ok"], true, "{answer}");
    assert!(
        answer["permalink"]
            .as_str()
            .is_some_and(|p| p.contains("example.slack.test"))
    );
    let perma = fake_calls(&fake)
        .iter()
        .filter(|(method, _)| method == "chat.getPermalink")
        .map(|(_, body)| body.clone())
        .collect::<Vec<_>>();
    assert_eq!(perma.last().unwrap()["message_ts"], "1700.5");
    assert_eq!(perma.last().unwrap()["channel"], "C1");
    // By received id.
    let answer = link(&executor, json!({ "message_id": fx.ext_id.clone() })).await;
    assert_eq!(answer["ok"], true, "{answer}");
    // By its copy's id (threadMessageId).
    let answer = link(
        &executor,
        json!({ "message_id": fx.thread_message_id.clone() }),
    )
    .await;
    assert_eq!(answer["ok"], true, "{answer}");
    // By an own post's row id.
    let own_post_id = uniq("postown");
    add_post(
        &pool,
        &own_post_id,
        &format!("external-message:{}", fx.ext_id),
        "slack:C1:1700.5",
        "1701.7",
        Some(&fx.thread_message_id),
        60,
    )
    .await;
    let answer = link(&executor, json!({ "message_id": own_post_id })).await;
    assert_eq!(answer["ok"], true, "{answer}");
    let perma = fake_calls(&fake)
        .iter()
        .filter(|(method, _)| method == "chat.getPermalink")
        .map(|(_, body)| body.clone())
        .collect::<Vec<_>>();
    assert_eq!(perma.last().unwrap()["message_ts"], "1701.7");
    // By the chat message it delivered: opens at that
    // post (its only part here).
    let answer = link(
        &executor,
        json!({ "message_id": fx.thread_message_id.clone() }),
    )
    .await;
    assert_eq!(answer["ok"], true, "{answer}");
    // Unknown id: not in this conversation.
    let answer = link(&executor, json!({ "message_id": "nope-not-here" })).await;
    assert_eq!(
        answer,
        json!({ "error": "No such message in this conversation." }),
        "{answer}"
    );
    // The platform has no link for that message.
    fake.state.lock().unwrap().link_mode = 1;
    let answer = link(&executor, json!({ "message_id": fx.ext_id.clone() })).await;
    assert_eq!(
        answer,
        json!({ "error": "The chat app has no link for that message." }),
        "{answer}"
    );
    // The platform call failed.
    fake.state.lock().unwrap().link_mode = 2;
    let answer = link(&executor, json!({ "message_id": fx.ext_id.clone() })).await;
    assert_eq!(
        answer,
        json!({ "error": "The chat app could not link that message." }),
        "{answer}"
    );
    // Bad argument shape (schema refuses before the
    // handler with the framework text; nothing is sent).
    fake.state.lock().unwrap().calls.clear();
    let answer = link(&executor, json!({ "message_id": 42 })).await;
    assert!(answer.get("error").is_some(), "{answer}");
    assert!(fake_calls(&fake).is_empty());
}

/// Acceptance 7 (C13): channel ids where one starts
/// with the other never mix — a post in `slack:C12`
/// is not this conversation's `slack:C1` post.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn channel_prefix_no_mix() {
    let pool = connect().await;
    let fx = setup(&pool, "chan1", &base_knobs()).await;
    let fake = fresh_fake();
    let (executor, _ctx) = make_executor(&pool, &fx, Arc::clone(&fake), &default_knobs(&fx)).await;
    // A newer post in the sibling channel C12, same
    // bot and space, answering the same thread message.
    let post_c12 = uniq("postc12");
    add_post(
        &pool,
        &post_c12,
        &format!("external-message:{}:2", fx.ext_id),
        "slack:C12:1700.5",
        "1703.1",
        Some(&fx.thread_message_id),
        30,
    )
    .await;
    let post_c1 = uniq("postc1");
    add_post(
        &pool,
        &post_c1,
        &format!("external-message:{}", fx.ext_id),
        "slack:C1:1700.5",
        "1703.2",
        Some(&fx.thread_message_id),
        60,
    )
    .await;
    // The C12 post is not named here.
    let answer = invoke(
        &executor,
        "get_team_chat_message_link",
        json!({ "message_id": post_c12 }),
    )
    .await;
    assert_eq!(
        answer,
        json!({ "error": "No such message in this conversation." }),
        "{answer}"
    );
    // The C1 post is.
    let answer = invoke(
        &executor,
        "get_team_chat_message_link",
        json!({ "message_id": post_c1 }),
    )
    .await;
    assert_eq!(answer["ok"], true, "{answer}");
    let perma = fake_calls(&fake)
        .iter()
        .filter(|(method, _)| method == "chat.getPermalink")
        .map(|(_, body)| body["message_ts"].clone())
        .collect::<Vec<_>>();
    assert_eq!(*perma.last().unwrap(), json!("1703.2"));
}

/// Seeds a three-part reply to the waking external
/// message in the waking thread (parts under
/// `external-message:<id>`, `:2`, `:3`).
async fn seed_reply_parts(pool: &PgPool, fx: &Fx, prefix: &str, newest_age: i64) {
    let thread = "slack:C1:1700.5";
    for (index, suffix) in ["", ":2", ":3"].iter().enumerate() {
        let age = newest_age + (2 - index as i64) * 10;
        add_post(
            pool,
            &format!("{prefix}{index}"),
            &format!("external-message:{}{suffix}", fx.ext_id),
            thread,
            &format!("1704.{}", index + 1),
            Some(&fx.thread_message_id),
            age,
        )
        .await;
    }
}

/// Records another person's message in the same
/// conversation; returns its ids.
async fn add_external(pool: &PgPool, fx: &Fx, sender: &str, event_ts: &str) -> (String, String) {
    let repo = TeamChatRepository::new(pool.clone());
    let row = repo
        .record(
            &fx.conv_db,
            &NewTeamMessage {
                event_id: event_ts,
                kind: "mention",
                sender_id: sender,
                sender_name: "Bee",
                sender_is_bot: false,
                content: "@bot question",
                reply_thread_id: Some("1700.5"),
            },
            "received",
        )
        .await
        .expect("external");
    let (row, conversation) = repo.load(&row.id).await.expect("load pair").expect("pair");
    repo.mirror_transcript(&row, &conversation, None)
        .await
        .expect("mirror");
    let row = repo
        .load_message_row(&row.id)
        .await
        .expect("load external")
        .expect("external row");
    (row.id.clone(), row.thread_message_id.expect("mirror"))
}

/// Seeds a bare run row (delegated chains in tests).
async fn add_run(pool: &PgPool, fx: &Fx, run_id: &str, delegated_from: Option<&str>) {
    let task_id = format!("task_{run_id}");
    sqlx::query(
        r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "updatedAt")
           VALUES ($1,$2,$3,$4,$5,'p','running',now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&task_id)
    .bind(&fx.space)
    .bind(&fx.bot)
    .bind(&fx.thread)
    .bind(&fx.owner)
    .execute(pool)
    .await
    .expect("task");
    sqlx::query(
        r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId",
             status, trigger, "delegatedFromRunId", "updatedAt")
           VALUES ($1,$2,$3,$4,$5,$6,'running','helper',$7,now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(run_id)
    .bind(&fx.space)
    .bind(&fx.bot)
    .bind(&fx.thread)
    .bind(&task_id)
    .bind(&fx.owner)
    .bind(delegated_from)
    .execute(pool)
    .await
    .expect("run");
}

const NOT_YOURS_TEXT: &str =
    "Only the person this post was written for or the bot's owner can delete it.";

/// Acceptance 8 (C14-C17): the requester deletes the
/// post written for them, all parts.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn delete_own_post_all_parts() {
    let pool = connect().await;
    let fx = setup(&pool, "del1", &base_knobs()).await;
    let prefix = uniq("part");
    seed_reply_parts(&pool, &fx, &prefix, 100).await;
    let fake = fresh_fake();
    let mut knobs = default_knobs(&fx);
    knobs.user_id = fx.other.clone();
    let (executor, _ctx) = make_executor(&pool, &fx, Arc::clone(&fake), &knobs).await;
    let answer = invoke(&executor, "delete_team_chat_message", json!({})).await;
    assert_eq!(
        answer,
        json!({ "ok": true, "deleted_count": 3 }),
        "{answer}"
    );
    for index in 0..3 {
        assert_eq!(
            post_handle(&pool, &format!("{prefix}{index}")).await,
            Some(String::new()),
            "part {index} handle cleared"
        );
    }
    let deletes: Vec<Value> = fake_calls(&fake)
        .iter()
        .filter(|(method, _)| method == "chat.delete")
        .map(|(_, body)| body["ts"].clone())
        .collect();
    assert_eq!(deletes.len(), 3, "{deletes:?}");
    // Deleting by the chat message it delivered takes
    // the whole reply too.
    let fx = setup(&pool, "del1b", &base_knobs()).await;
    let prefix = uniq("part");
    seed_reply_parts(&pool, &fx, &prefix, 100).await;
    let fake = fresh_fake();
    let mut knobs = default_knobs(&fx);
    knobs.user_id = fx.other.clone();
    let (executor, _ctx) = make_executor(&pool, &fx, Arc::clone(&fake), &knobs).await;
    let answer = invoke(
        &executor,
        "delete_team_chat_message",
        json!({ "message_id": fx.thread_message_id.clone() }),
    )
    .await;
    assert_eq!(
        answer,
        json!({ "ok": true, "deleted_count": 3 }),
        "{answer}"
    );
}

/// Acceptance 9 (C15): another person in the same
/// channel is refused before any claim or request.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn delete_refused_for_other_person() {
    let pool = connect().await;
    let fx = setup(&pool, "del2", &base_knobs()).await;
    let (ext2, mirror2) = add_external(&pool, &fx, "U2", "1700.77").await;
    let post_id = uniq("post");
    add_post(
        &pool,
        &post_id,
        &format!("external-message:{ext2}"),
        "slack:C1:1700.5",
        "1705.1",
        Some(&mirror2),
        50,
    )
    .await;
    let fake = fresh_fake();
    let mut knobs = default_knobs(&fx);
    knobs.user_id = fx.other.clone();
    let (executor, _ctx) = make_executor(&pool, &fx, Arc::clone(&fake), &knobs).await;
    let answer = invoke(
        &executor,
        "delete_team_chat_message",
        json!({ "message_id": post_id }),
    )
    .await;
    assert_eq!(answer, json!({ "error": NOT_YOURS_TEXT }), "{answer}");
    assert!(fake_calls(&fake).is_empty(), "no request went out");
    assert_eq!(
        post_handle(&pool, &post_id).await.as_deref(),
        Some("1705.1")
    );
    assert_eq!(
        effect_count(&pool, &fx.run_id).await,
        0,
        "decided before claim"
    );
}

/// Acceptance 10/11 (C15): the bot's creator and a
/// space owner delete any post from the app; from a
/// channel run only their own; a plain member from
/// the app only theirs.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn delete_owner_paths() {
    let pool = connect().await;
    // (a) Bot creator from the app deletes another's post.
    let fx = setup(&pool, "del3a", &base_knobs()).await;
    let (ext2, mirror2) = add_external(&pool, &fx, "U2", "1700.81").await;
    let post_id = uniq("post");
    add_post(
        &pool,
        &post_id,
        &format!("external-message:{ext2}"),
        "slack:C1:1700.5",
        "1705.2",
        Some(&mirror2),
        50,
    )
    .await;
    let fake = fresh_fake();
    let mut knobs = default_knobs(&fx);
    knobs.trigger = "user".to_owned();
    knobs.user_id = fx.owner.clone();
    let (executor, _ctx) = make_executor(&pool, &fx, Arc::clone(&fake), &knobs).await;
    let answer = invoke(
        &executor,
        "delete_team_chat_message",
        json!({ "message_id": post_id }),
    )
    .await;
    assert_eq!(
        answer,
        json!({ "ok": true, "deleted_count": 1 }),
        "{answer}"
    );
    // (b) The same creator from a channel run deletes
    // only posts written for the waking sender.
    let mut setup_knobs = base_knobs();
    setup_knobs.channel_marker = true;
    setup_knobs.event_ts = "1700.82".to_owned();
    let fx = setup(&pool, "del3b", &setup_knobs).await;
    let (ext2, mirror2) = add_external(&pool, &fx, "U2", "1700.83").await;
    let foreign = uniq("post");
    add_post(
        &pool,
        &foreign,
        &format!("external-message:{ext2}"),
        "slack:C1:1700.5",
        "1705.3",
        Some(&mirror2),
        50,
    )
    .await;
    let own = uniq("post");
    add_post(
        &pool,
        &own,
        &format!("external-message:{}", fx.ext_id),
        "slack:C1:1700.5",
        "1705.4",
        Some(&fx.thread_message_id),
        40,
    )
    .await;
    let fake = fresh_fake();
    let (executor, _ctx) = make_executor(&pool, &fx, Arc::clone(&fake), &default_knobs(&fx)).await;
    let answer = invoke(
        &executor,
        "delete_team_chat_message",
        json!({ "message_id": foreign }),
    )
    .await;
    assert_eq!(answer, json!({ "error": NOT_YOURS_TEXT }), "{answer}");
    let answer = invoke(
        &executor,
        "delete_team_chat_message",
        json!({ "message_id": own }),
    )
    .await;
    assert_eq!(
        answer,
        json!({ "ok": true, "deleted_count": 1 }),
        "{answer}"
    );
    // (c) A space owner from the app deletes any post.
    let fx = setup(&pool, "del3c", &base_knobs()).await;
    sqlx::query(
        r#"UPDATE space_members SET role = 'owner' WHERE "spaceId" = $1 AND "userId" = $2"#,
    )
    .bind(&fx.space)
    .bind(&fx.other)
    .execute(&pool)
    .await
    .expect("promote");
    let (ext2, mirror2) = add_external(&pool, &fx, "U2", "1700.84").await;
    let post_id = uniq("post");
    add_post(
        &pool,
        &post_id,
        &format!("external-message:{ext2}"),
        "slack:C1:1700.5",
        "1705.5",
        Some(&mirror2),
        50,
    )
    .await;
    let fake = fresh_fake();
    let mut knobs = default_knobs(&fx);
    knobs.trigger = "user".to_owned();
    knobs.user_id = fx.other.clone();
    let (executor, _ctx) = make_executor(&pool, &fx, Arc::clone(&fake), &knobs).await;
    let answer = invoke(
        &executor,
        "delete_team_chat_message",
        json!({ "message_id": post_id }),
    )
    .await;
    assert_eq!(
        answer,
        json!({ "ok": true, "deleted_count": 1 }),
        "{answer}"
    );
    // (d) A plain member from the app: only theirs.
    let fx = setup(&pool, "del3d", &base_knobs()).await;
    let (ext2, mirror2) = add_external(&pool, &fx, "U2", "1700.85").await;
    let post_id = uniq("post");
    add_post(
        &pool,
        &post_id,
        &format!("external-message:{ext2}"),
        "slack:C1:1700.5",
        "1705.6",
        Some(&mirror2),
        50,
    )
    .await;
    let fake = fresh_fake();
    let mut knobs = default_knobs(&fx);
    knobs.trigger = "user".to_owned();
    knobs.user_id = fx.other.clone();
    let (executor, _ctx) = make_executor(&pool, &fx, Arc::clone(&fake), &knobs).await;
    let answer = invoke(
        &executor,
        "delete_team_chat_message",
        json!({ "message_id": post_id }),
    )
    .await;
    assert_eq!(answer, json!({ "error": NOT_YOURS_TEXT }), "{answer}");
    assert!(fake_calls(&fake).is_empty());
}

/// Acceptance 12 (C14): a delegated answer belongs
/// to the first asker; a delegation circle belongs
/// to nobody.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn delete_delegated_and_cycle() {
    let pool = connect().await;
    let fx = setup(&pool, "del4", &base_knobs()).await;
    let helper_run = format!("run_helper_{}", uniq("h"));
    add_run(&pool, &fx, &helper_run, Some(&fx.run_id)).await;
    let delegated_post = uniq("post");
    add_post(
        &pool,
        &delegated_post,
        &format!("team-chat-run:{helper_run}"),
        "slack:C1:1700.5",
        "1705.7",
        Some(&fx.thread_message_id),
        50,
    )
    .await;
    let fake = fresh_fake();
    let mut knobs = default_knobs(&fx);
    knobs.user_id = fx.other.clone();
    let (executor, _ctx) = make_executor(&pool, &fx, Arc::clone(&fake), &knobs).await;
    let answer = invoke(
        &executor,
        "delete_team_chat_message",
        json!({ "message_id": delegated_post }),
    )
    .await;
    assert_eq!(
        answer,
        json!({ "ok": true, "deleted_count": 1 }),
        "{answer}"
    );
    // Circle: runC -> runD -> runC.
    let run_c = format!("run_c_{}", uniq("c"));
    let run_d = format!("run_d_{}", uniq("d"));
    add_run(&pool, &fx, &run_c, Some(&run_d)).await;
    add_run(&pool, &fx, &run_d, Some(&run_c)).await;
    let cyclic_post = uniq("post");
    add_post(
        &pool,
        &cyclic_post,
        &format!("team-chat-run:{run_c}"),
        "slack:C1:1700.5",
        "1705.8",
        Some(&fx.thread_message_id),
        40,
    )
    .await;
    let fake = fresh_fake();
    let mut knobs = default_knobs(&fx);
    knobs.user_id = fx.other.clone();
    let (executor, _ctx) = make_executor(&pool, &fx, Arc::clone(&fake), &knobs).await;
    let answer = invoke(
        &executor,
        "delete_team_chat_message",
        json!({ "message_id": cyclic_post }),
    )
    .await;
    assert_eq!(answer, json!({ "error": NOT_YOURS_TEXT }), "{answer}");
    assert!(fake_calls(&fake).is_empty());
}

/// Acceptance 13 (C14, C15): batch and overheard
/// runs may delete nothing.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn delete_batch_and_overheard_refused() {
    let pool = connect().await;
    let mut knobs = base_knobs();
    knobs.batch_context = Some("batch-1");
    knobs.event_ts = "1700.91".to_owned();
    let fx = setup(&pool, "del5a", &knobs).await;
    let post_id = uniq("post");
    add_post(
        &pool,
        &post_id,
        &format!("external-message:{}", fx.ext_id),
        "slack:C1:1700.5",
        "1705.9",
        Some(&fx.thread_message_id),
        50,
    )
    .await;
    let fake = fresh_fake();
    let mut run_knobs = default_knobs(&fx);
    run_knobs.user_id = fx.other.clone();
    let (executor, _ctx) = make_executor(&pool, &fx, Arc::clone(&fake), &run_knobs).await;
    let answer = invoke(
        &executor,
        "delete_team_chat_message",
        json!({ "message_id": post_id }),
    )
    .await;
    assert_eq!(answer, json!({ "error": NOT_YOURS_TEXT }), "{answer}");
    assert!(fake_calls(&fake).is_empty());
    // Overheard (ambient waking).
    let mut knobs = base_knobs();
    knobs.waking_kind = "ambient";
    knobs.event_ts = "1700.92".to_owned();
    let fx = setup(&pool, "del5b", &knobs).await;
    let post_id = uniq("post");
    add_post(
        &pool,
        &post_id,
        &format!("external-message:{}", fx.ext_id),
        "slack:C1:1700.5",
        "1705.10",
        Some(&fx.thread_message_id),
        50,
    )
    .await;
    let fake = fresh_fake();
    let mut run_knobs = default_knobs(&fx);
    run_knobs.user_id = fx.other.clone();
    let (executor, _ctx) = make_executor(&pool, &fx, Arc::clone(&fake), &run_knobs).await;
    let answer = invoke(
        &executor,
        "delete_team_chat_message",
        json!({ "message_id": post_id }),
    )
    .await;
    assert_eq!(answer, json!({ "error": NOT_YOURS_TEXT }), "{answer}");
    assert!(fake_calls(&fake).is_empty());
}

/// Acceptance 14 (C13, C16): a reply split over a
/// page border is read together; 1,001 newer posts
/// of others bury the reply past the scan bound.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn delete_across_pages_and_scan_bound() {
    let pool = connect().await;
    let fx = setup(&pool, "del6", &base_knobs()).await;
    let (ext2, mirror2) = add_external(&pool, &fx, "U2", "1700.95").await;
    // 48 newer posts written for U2 fill page one; the
    // reply's parts straddle the border after them.
    for index in 0..48 {
        add_post(
            &pool,
            &uniq("filler"),
            &format!("external-message:{ext2}:{}", index + 2),
            "slack:C1:1700.5",
            &format!("1706.{index}"),
            Some(&mirror2),
            1 + index,
        )
        .await;
    }
    let prefix = uniq("part");
    seed_reply_parts(&pool, &fx, &prefix, 100).await;
    let fake = fresh_fake();
    let mut knobs = default_knobs(&fx);
    knobs.user_id = fx.other.clone();
    let (executor, _ctx) = make_executor(&pool, &fx, Arc::clone(&fake), &knobs).await;
    let answer = invoke(&executor, "delete_team_chat_message", json!({})).await;
    assert_eq!(
        answer,
        json!({ "ok": true, "deleted_count": 3 }),
        "{answer}"
    );
    // 1,001 newer posts of others: not found.
    let fx = setup(&pool, "del6b", &base_knobs()).await;
    let (ext2, mirror2) = add_external(&pool, &fx, "U2", "1700.96").await;
    let buried = uniq("buried");
    add_post(
        &pool,
        &format!("{buried}0"),
        &format!("external-message:{}", fx.ext_id),
        "slack:C1:1700.5",
        "1706.9999",
        Some(&fx.thread_message_id),
        5000,
    )
    .await;
    sqlx::query(
        r#"INSERT INTO messaging_outbound
             (id, "idempotencyKey", kind, "threadId", body, status,
              "providerHandle", "sourceMessageId", "createdAt", "updatedAt")
           SELECT 'fill_' || $1 || '_' || g,
                  'external-message:' || $2 || ':' || (g + 1),
                  'team', 'slack:C1:1700.5', 'post', 'sent',
                  '1706.' || g, $3,
                  now() - make_interval(secs => g::double precision),
                  now() - make_interval(secs => g::double precision)
           FROM generate_series(1, 1001) g"#,
    )
    .bind(&buried)
    .bind(&ext2)
    .bind(&mirror2)
    .execute(&pool)
    .await
    .expect("fillers");
    let fake = fresh_fake();
    let mut knobs = default_knobs(&fx);
    knobs.user_id = fx.other.clone();
    let (executor, _ctx) = make_executor(&pool, &fx, Arc::clone(&fake), &knobs).await;
    let answer = invoke(&executor, "delete_team_chat_message", json!({})).await;
    assert_eq!(
        answer,
        json!({ "error": "No message you sent in this conversation matches." }),
        "{answer}"
    );
    assert!(fake_calls(&fake).is_empty());
}

/// Acceptance 15 (C17): the second part of three
/// fails: the count and partial answer stand, and
/// the next call deletes the rest.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn delete_partial_then_rest() {
    let pool = connect().await;
    let fx = setup(&pool, "del7", &base_knobs()).await;
    let prefix = uniq("part");
    seed_reply_parts(&pool, &fx, &prefix, 100).await;
    let fake = fresh_fake();
    fake.state.lock().unwrap().delete_ok_before_fail = Some(1);
    let mut knobs = default_knobs(&fx);
    knobs.user_id = fx.other.clone();
    let (executor, _ctx) = make_executor(&pool, &fx, Arc::clone(&fake), &knobs).await;
    let answer = invoke(&executor, "delete_team_chat_message", json!({})).await;
    assert_eq!(
        answer,
        json!({
            "ok": true,
            "deleted_count": 1,
            "partial": true,
            "error": "Could not delete every part of that message.",
        }),
        "{answer}"
    );
    fake.state.lock().unwrap().delete_ok_before_fail = None;
    let answer = invoke(&executor, "delete_team_chat_message", json!({})).await;
    assert_eq!(
        answer,
        json!({ "ok": true, "deleted_count": 2 }),
        "{answer}"
    );
    for index in 0..3 {
        assert_eq!(
            post_handle(&pool, &format!("{prefix}{index}")).await,
            Some(String::new())
        );
    }
}

/// C2: a subagent execution is offered neither the
/// broadcast nor the delete (the handler guard).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn subagent_executions_hide_broadcast_and_delete() {
    let pool = connect().await;
    let fx = setup(&pool, "sub1", &base_knobs()).await;
    let prefix = uniq("part");
    seed_reply_parts(&pool, &fx, &prefix, 100).await;
    let fake = fresh_fake();
    let mut knobs = default_knobs(&fx);
    knobs.user_id = fx.other.clone();
    let (executor, _ctx) = make_executor(&pool, &fx, Arc::clone(&fake), &knobs).await;
    let subagent = json!(["pi-tool", "worker", "c1"]).to_string();
    let answer = invoke_as(
        &executor,
        "broadcast_team_chat_reply",
        json!({ "message": "share" }),
        &subagent,
    )
    .await;
    assert_eq!(
        answer,
        json!({ "error": "broadcast_team_chat_reply is not available in this run." }),
        "{answer}"
    );
    let answer = invoke_as(&executor, "delete_team_chat_message", json!({}), &subagent).await;
    assert_eq!(
        answer,
        json!({ "error": "delete_team_chat_message is not available in this run." }),
        "{answer}"
    );
    assert!(fake_calls(&fake).is_empty());
}
