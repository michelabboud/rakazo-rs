//! MSG-15 acceptance: one ambient pass per quiet
//! conversation — quiet-window deferral, promotion,
//! policies and digests, batching, concurrency, and
//! the setup usage row.

use std::sync::{Arc, Mutex as StdMutex};

use rakazo_adapters::object_storage::BoxFuture;
use rakazo_adapters::{
    AdapterDescriptor, AgentEventStream, AgentRunRequest, AgentRuntime, AgentRuntimeCapabilities,
    AgentRuntimeEvent, AgentUsage,
};
use rakazo_core::team_chat_judge::JudgeDecision;
use rakazo_db::queue::PgJobQueue;
use rakazo_db::team_chat::{NewTeamMessage, TeamChatRepository};
use rakazo_worker::team_chat_ambient::{
    EngagementJudge, JudgeCall, JudgeCallMessage, ModelJudge, ambient_handler, run_ambient,
};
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

/// A judged conversation the way the bridge leaves it:
/// observed messages with the ambient job queued.
struct Fixture {
    conversation_db: String,
    seq: i64,
}

impl Fixture {
    async fn new(pool: &PgPool, p: &Person, conversation_id: &str) -> Self {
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
        Fixture {
            conversation_db: conversation.id,
            seq: 0,
        }
    }

    /// One observed message aged `age_secs` into the past.
    async fn message(
        &mut self,
        pool: &PgPool,
        sender_id: &str,
        sender_name: &str,
        is_bot: bool,
        content: &str,
        age_secs: i64,
    ) -> String {
        self.seq += 1;
        let event_id = format!("1700.{}", 1000 + self.seq);
        let repo = TeamChatRepository::new(pool.clone());
        let row = repo
            .record(
                &self.conversation_db,
                &NewTeamMessage {
                    event_id: &event_id,
                    kind: "ambient",
                    sender_id,
                    sender_name,
                    sender_is_bot: is_bot,
                    content,
                    reply_thread_id: None,
                },
                "observed",
            )
            .await
            .expect("record");
        sqlx::query(
            r#"UPDATE external_messages
                  SET "createdAt" = now() - ($2 || ' seconds')::interval
                WHERE id = $1"#,
        )
        .bind(&row.id)
        .bind(age_secs.to_string())
        .execute(pool)
        .await
        .expect("age");
        row.id
    }
}

/// The scripted judge: a fixed answer, every call kept,
/// and optionally one message inserted mid-call.
struct ScriptedJudge {
    decision: JudgeDecision,
    calls: Arc<StdMutex<Vec<JudgeCall>>>,
    insert_during: Option<(PgPool, String, String)>,
}

impl ScriptedJudge {
    fn new(decision: JudgeDecision) -> Arc<Self> {
        Arc::new(Self {
            decision,
            calls: Arc::new(StdMutex::new(Vec::new())),
            insert_during: None,
        })
    }
    fn no() -> Arc<Self> {
        Self::new(JudgeDecision::default())
    }
    fn calls(&self) -> Vec<JudgeCall> {
        self.calls.lock().unwrap().clone()
    }
}

impl EngagementJudge for ScriptedJudge {
    fn decide<'a>(&'a self, input: JudgeCall) -> BoxFuture<'a, Result<JudgeDecision, String>> {
        Box::pin(async move {
            self.calls.lock().unwrap().push(input.clone());
            if let Some((pool, conversation_db, event_id)) = &self.insert_during {
                let repo = TeamChatRepository::new(pool.clone());
                let _ = repo
                    .record(
                        conversation_db,
                        &NewTeamMessage {
                            event_id,
                            kind: "ambient",
                            sender_id: "U9",
                            sender_name: "Late",
                            sender_is_bot: false,
                            content: "arrived during the call",
                            reply_thread_id: None,
                        },
                        "observed",
                    )
                    .await;
            }
            Ok(self.decision.clone())
        })
    }
}

async fn status_of(pool: &PgPool, external_id: &str) -> String {
    sqlx::query_scalar(r#"SELECT status FROM external_messages WHERE id = $1"#)
        .bind(external_id)
        .fetch_one(pool)
        .await
        .expect("status")
}

async fn ambient_job_at(
    pool: &PgPool,
    conversation_db: &str,
) -> Option<chrono::DateTime<chrono::Utc>> {
    sqlx::query_scalar(r#"SELECT run_at FROM public.rakazo_jobs WHERE key = $1"#)
        .bind(format!("team_chat.ambient:{conversation_db}"))
        .fetch_optional(pool)
        .await
        .expect("ambient job")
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

async fn pass(pool: &PgPool, judge: &dyn EngagementJudge, conversation_db: &str) {
    run_ambient(pool, None, Some(judge), conversation_db)
        .await
        .expect("ambient pass");
}

async fn cleanup(pool: &PgPool, p: &Person) {
    let queries = [
        r#"DELETE FROM public.rakazo_jobs WHERE key IN (SELECT 'run:' || id FROM runs WHERE "spaceId" = $1)"#,
        r#"DELETE FROM public.rakazo_jobs WHERE key LIKE 'team_chat.%'"#,
        r#"DELETE FROM usage_records WHERE "spaceId" = $1"#,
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

async fn set_bot_ambient(pool: &PgPool, p: &Person, enabled: bool) {
    sqlx::query(r#"UPDATE bots SET "teamChatAmbientEnabled" = $2 WHERE id = $1"#)
        .bind(&p.bot)
        .bind(enabled)
        .execute(pool)
        .await
        .expect("bot ambient");
}

async fn set_conv_ambient(pool: &PgPool, conversation_db: &str, enabled: Option<bool>) {
    sqlx::query(r#"UPDATE external_conversations SET "teamChatAmbientEnabled" = $2 WHERE id = $1"#)
        .bind(conversation_db)
        .bind(enabled)
        .execute(pool)
        .await
        .expect("conv ambient");
}

async fn set_policies(pool: &PgPool, conversation_db: &str, policies_json: &str) {
    sqlx::query(
        "UPDATE external_conversations SET \"automatedSenderPolicies\" = $2::jsonb WHERE id = $1",
    )
    .bind(conversation_db)
    .bind(policies_json)
    .execute(pool)
    .await
    .expect("policies");
}

/// The fake runtime for the usage case: one usage
/// event, then a yes answer.
struct FakeRuntime;

impl AgentRuntime for FakeRuntime {
    fn describe(&self) -> AdapterDescriptor<AgentRuntimeCapabilities> {
        AdapterDescriptor {
            id: "fake".to_owned(),
            contract_version: "1".to_owned(),
            adapter_version: "0.1.0".to_owned(),
            capabilities: AgentRuntimeCapabilities {
                streaming: true,
                compaction: false,
                tools: false,
                scripted: false,
            },
        }
    }

    fn run<'a>(
        &'a self,
        _request: AgentRunRequest,
        _context: Option<rakazo_adapters::PartialAdapterContext>,
    ) -> AgentEventStream<'a> {
        Box::pin(futures::stream::iter(vec![
            Ok(AgentRuntimeEvent::Usage {
                accounted: None,
                provider: "fakeprov".to_owned(),
                model: "fakemodel".to_owned(),
                call_id: Some(uniq("call")),
                operation_kind: None,
                agent_id: None,
                billing: None,
                usage: AgentUsage {
                    input_tokens: Some(10),
                    output_tokens: Some(5),
                    cost_usd: Some(0.001),
                    ..Default::default()
                },
            }),
            Ok(AgentRuntimeEvent::Done {
                text: Some(
                    "{\"act\":true,\"reason\":\"directly asked\",\"asked_by\":\"1700.1001\"}"
                        .to_owned(),
                ),
            }),
        ]))
    }

    fn abort<'a>(&'a self, _run_id: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }
}

/// Acceptance 1: a message inside the quiet window is
/// left waiting; once quiet, the judge sees the batch.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn quiet_window_defers_then_judges() {
    let pool = connect().await;
    let p = person(&pool, "ta1").await;
    set_bot_ambient(&pool, &p, true).await;
    let mut fx = Fixture::new(&pool, &p, "slack:C1").await;
    let first = fx.message(&pool, "U1", "Ann", false, "hi", 20).await;
    let second = fx.message(&pool, "U2", "Bob", false, "there", 15).await;
    let third = fx.message(&pool, "U1", "Ann", false, "anyone?", 10).await;
    let judge = ScriptedJudge::no();
    pass(&pool, &*judge, &fx.conversation_db).await;
    assert!(judge.calls().is_empty(), "still inside the quiet window");
    for id in [&first, &second, &third] {
        assert_eq!(status_of(&pool, id).await, "observed");
    }
    let due = ambient_job_at(&pool, &fx.conversation_db)
        .await
        .expect("next pass scheduled");
    assert!(due > chrono::Utc::now(), "scheduled for the quiet time");
    // Age the newest past the window and judge for real.
    sqlx::query(
        "UPDATE external_messages SET \"createdAt\" = now() - interval '16 seconds' WHERE id = $1",
    )
    .bind(&third)
    .execute(&pool)
    .await
    .expect("age newest");
    pass(&pool, &*judge, &fx.conversation_db).await;
    let calls = judge.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].messages.len(), 3, "the whole batch");
    for id in [&first, &second, &third] {
        assert_eq!(status_of(&pool, id).await, "ignored");
    }
    cleanup(&pool, &p).await;
}

/// Acceptance 2: yes promotes the named trigger, the
/// rest are ignored with the batch recorded.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn yes_promotes_the_named_trigger() {
    let pool = connect().await;
    let p = person(&pool, "ta2").await;
    set_bot_ambient(&pool, &p, true).await;
    let mut fx = Fixture::new(&pool, &p, "slack:C1").await;
    let first = fx.message(&pool, "U1", "Ann", false, "one", 60).await;
    let second = fx.message(&pool, "U2", "Bob", false, "@bot help", 50).await;
    let third = fx.message(&pool, "U1", "Ann", false, "three", 40).await;
    let judge = ScriptedJudge::new(JudgeDecision {
        act: true,
        reason: Some("Bob asked directly".to_owned()),
        asked_by_event_id: Some("1700.1002".to_owned()),
    });
    pass(&pool, &*judge, &fx.conversation_db).await;
    assert_eq!(status_of(&pool, &second).await, "running");
    assert_eq!(status_of(&pool, &first).await, "ignored");
    assert_eq!(status_of(&pool, &third).await, "ignored");
    let reason: Option<String> =
        sqlx::query_scalar(r#"SELECT "engagementReason" FROM external_messages WHERE id = $1"#)
            .bind(&second)
            .fetch_one(&pool)
            .await
            .expect("trigger row");
    assert_eq!(reason.as_deref(), Some("Bob asked directly"));
    let batch_context: String =
        sqlx::query_scalar(r#"SELECT "batchContext" FROM external_messages WHERE id = $1"#)
            .bind(&second)
            .fetch_one(&pool)
            .await
            .expect("batch");
    let parsed: serde_json::Value = serde_json::from_str(&batch_context).expect("batch json");
    assert_eq!(parsed["messageIds"].as_array().expect("ids").len(), 3);
    assert_eq!(runs_for(&pool, &p.bot).await, 1);
    cleanup(&pool, &p).await;
}

/// Acceptance 2b: an unknown or missing asked_by
/// promotes the latest message.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn yes_without_a_known_ask_promotes_latest() {
    let pool = connect().await;
    let p = person(&pool, "ta3").await;
    set_bot_ambient(&pool, &p, true).await;
    let mut fx = Fixture::new(&pool, &p, "slack:C1").await;
    let _first = fx.message(&pool, "U1", "Ann", false, "one", 60).await;
    let latest = fx.message(&pool, "U2", "Bob", false, "two", 50).await;
    let judge = ScriptedJudge::new(JudgeDecision {
        act: true,
        reason: Some("worth answering".to_owned()),
        asked_by_event_id: Some("no-such-event".to_owned()),
    });
    pass(&pool, &*judge, &fx.conversation_db).await;
    assert_eq!(status_of(&pool, &latest).await, "running");
    cleanup(&pool, &p).await;
}

/// Acceptance 4/5: off means ignored (mirrored), and
/// the room switch overrides the bot switch.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn ambient_switches_and_mirroring() {
    let pool = connect().await;
    let p = person(&pool, "ta4").await;
    let mut fx = Fixture::new(&pool, &p, "slack:C1").await;
    let msg = fx.message(&pool, "U1", "Ann", false, "hi", 60).await;
    let judge = ScriptedJudge::new(JudgeDecision {
        act: true,
        reason: Some("asked".to_owned()),
        asked_by_event_id: None,
    });
    // Bot off by default: ignored, mirrored, never judged.
    pass(&pool, &*judge, &fx.conversation_db).await;
    assert_eq!(status_of(&pool, &msg).await, "ignored");
    assert!(judge.calls().is_empty());
    let mirrored: Option<String> =
        sqlx::query_scalar(r#"SELECT "threadMessageId" FROM external_messages WHERE id = $1"#)
            .bind(&msg)
            .fetch_one(&pool)
            .await
            .expect("row");
    assert!(mirrored.is_some(), "mirrored before the ignore");
    // Room on over bot off: judged and promoted.
    let mut fx2 = Fixture::new(&pool, &p, "slack:C2").await;
    set_conv_ambient(&pool, &fx2.conversation_db, Some(true)).await;
    let msg2 = fx2.message(&pool, "U1", "Ann", false, "@bot hi", 60).await;
    pass(&pool, &*judge, &fx2.conversation_db).await;
    assert_eq!(status_of(&pool, &msg2).await, "running");
    assert_eq!(judge.calls().len(), 1);
    cleanup(&pool, &p).await;
}

/// Acceptance 6: bot senders by policy — none and
/// ignore dropped unseen, user read as a person,
/// action answered without the judge.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn sender_policies_gate_the_batch() {
    let pool = connect().await;
    let p = person(&pool, "ta5").await;
    set_bot_ambient(&pool, &p, true).await;
    let mut fx = Fixture::new(&pool, &p, "slack:C1").await;
    set_policies(
        &pool,
        &fx.conversation_db,
        r#"{"B2":{"name":"Skipper","mode":"ignore"},
            "B3":{"name":"Humanish","mode":"user"},
            "B4":{"name":"Actionable","mode":"action"}}"#,
    )
    .await;
    let person_msg = fx.message(&pool, "U1", "Ann", false, "hello", 90).await;
    let no_policy = fx.message(&pool, "B1", "NoPolicy", true, "beep", 80).await;
    let ignored_bot = fx.message(&pool, "B2", "Skipper", true, "beep", 70).await;
    let user_bot = fx
        .message(&pool, "B3", "Humanish", true, "actually a person", 60)
        .await;
    let action_bot = fx
        .message(&pool, "B4", "Actionable", true, "needs the bot", 50)
        .await;
    let judge = ScriptedJudge::no();
    pass(&pool, &*judge, &fx.conversation_db).await;
    assert!(judge.calls().is_empty(), "the action sender decides alone");
    assert_eq!(status_of(&pool, &action_bot).await, "running");
    let reason: Option<String> =
        sqlx::query_scalar(r#"SELECT "engagementReason" FROM external_messages WHERE id = $1"#)
            .bind(&action_bot)
            .fetch_one(&pool)
            .await
            .expect("reason");
    assert_eq!(
        reason.as_deref(),
        Some("Actionable is configured as actionable.")
    );
    for id in [&person_msg, &no_policy, &ignored_bot, &user_bot] {
        assert_eq!(status_of(&pool, id).await, "ignored");
    }
    cleanup(&pool, &p).await;
}

/// Acceptance 6b: a user-mode bot sender reaches the
/// judge like a person.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn user_mode_bot_reaches_the_judge() {
    let pool = connect().await;
    let p = person(&pool, "ta6").await;
    set_bot_ambient(&pool, &p, true).await;
    let mut fx = Fixture::new(&pool, &p, "slack:C1").await;
    set_policies(
        &pool,
        &fx.conversation_db,
        r#"{"B3":{"name":"Humanish","mode":"user"}}"#,
    )
    .await;
    let _person_msg = fx.message(&pool, "U1", "Ann", false, "hello", 60).await;
    let _user_bot = fx
        .message(&pool, "B3", "Humanish", true, "from a bot account", 50)
        .await;
    let judge = ScriptedJudge::no();
    pass(&pool, &*judge, &fx.conversation_db).await;
    let calls = judge.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].messages.len(),
        2,
        "person and user-mode bot both judged"
    );
    cleanup(&pool, &p).await;
}

/// Acceptance 7: a rollup digest sender waits out its
/// period between decisions, then is due again.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn digest_sender_rolls_up() {
    let pool = connect().await;
    let p = person(&pool, "ta7").await;
    set_bot_ambient(&pool, &p, true).await;
    let mut fx = Fixture::new(&pool, &p, "slack:C1").await;
    set_policies(
        &pool,
        &fx.conversation_db,
        r#"{"B9":{"name":"Digest","mode":"rollup","rollupHours":6}}"#,
    )
    .await;
    let digest1 = fx
        .message(&pool, "B9", "Digest", true, "first digests", 120)
        .await;
    let person1 = fx.message(&pool, "U1", "Ann", false, "hello", 110).await;
    let judge = ScriptedJudge::no();
    pass(&pool, &*judge, &fx.conversation_db).await;
    assert_eq!(judge.calls().len(), 1, "never decided means due");
    assert_eq!(judge.calls()[0].messages.len(), 2);
    assert_eq!(status_of(&pool, &digest1).await, "ignored");
    assert_eq!(status_of(&pool, &person1).await, "ignored");
    // A fresh digest message now waits out the period.
    let digest2 = fx
        .message(&pool, "B9", "Digest", true, "second batch", 60)
        .await;
    let person2 = fx.message(&pool, "U1", "Ann", false, "again", 50).await;
    pass(&pool, &*judge, &fx.conversation_db).await;
    let calls = judge.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1].messages.len(), 1, "the waiting digest stays out");
    assert_eq!(calls[1].messages[0].sender_id, "U1");
    assert_eq!(
        status_of(&pool, &digest2).await,
        "observed",
        "still waiting"
    );
    assert_eq!(status_of(&pool, &person2).await, "ignored");
    let due = ambient_job_at(&pool, &fx.conversation_db)
        .await
        .expect("digest due scheduled");
    assert!(
        due > chrono::Utc::now() + chrono::Duration::hours(5),
        "next pass at the digest due time: {due}"
    );
    cleanup(&pool, &p).await;
}

/// Acceptance 8: a room holding only waiting digests
/// is not judged, and its next pass lands at the due.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn all_waiting_digests_skip_the_judge() {
    let pool = connect().await;
    let p = person(&pool, "ta8").await;
    set_bot_ambient(&pool, &p, true).await;
    let mut fx = Fixture::new(&pool, &p, "slack:C1").await;
    set_policies(
        &pool,
        &fx.conversation_db,
        r#"{"B9":{"name":"Digest","mode":"rollup","rollupHours":6}}"#,
    )
    .await;
    let _first = fx.message(&pool, "B9", "Digest", true, "first", 120).await;
    let judge = ScriptedJudge::no();
    pass(&pool, &*judge, &fx.conversation_db).await;
    assert_eq!(judge.calls().len(), 1, "first batch decided");
    let waiting = fx.message(&pool, "B9", "Digest", true, "second", 60).await;
    pass(&pool, &*judge, &fx.conversation_db).await;
    assert_eq!(judge.calls().len(), 1, "nothing decidable, no call");
    assert_eq!(status_of(&pool, &waiting).await, "observed");
    let due = ambient_job_at(&pool, &fx.conversation_db)
        .await
        .expect("due scheduled");
    assert!(due > chrono::Utc::now() + chrono::Duration::hours(5));
    cleanup(&pool, &p).await;
}

/// Acceptance 9: 250 waiting messages decide in
/// batches of 100 across three passes.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn large_backlog_decides_in_batches() {
    let pool = connect().await;
    let p = person(&pool, "ta9").await;
    set_bot_ambient(&pool, &p, true).await;
    let mut fx = Fixture::new(&pool, &p, "slack:C1").await;
    let mut ids = Vec::new();
    for _ in 0..250 {
        ids.push(fx.message(&pool, "U1", "Ann", false, "waiting", 3600).await);
    }
    let judge = ScriptedJudge::no();
    for pass_no in 1..=3 {
        pass(&pool, &*judge, &fx.conversation_db).await;
        let ignored: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM external_messages WHERE "externalConversationId" = $1 AND status = 'ignored'"#,
        )
        .bind(&fx.conversation_db)
        .fetch_one(&pool)
        .await
        .expect("ignored count");
        assert_eq!(ignored, (pass_no * 100).min(250), "after pass {pass_no}");
    }
    let calls = judge.calls();
    assert_eq!(calls.len(), 3);
    assert!(calls.iter().all(|call| call.messages.len() == 20));
    for id in &ids {
        assert_eq!(status_of(&pool, id).await, "ignored");
    }
    cleanup(&pool, &p).await;
}

/// Acceptance 10: a message arriving during the model
/// call stays for the next pass, which is scheduled.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn arrival_during_the_call_waits_for_next_pass() {
    let pool = connect().await;
    let p = person(&pool, "ta10").await;
    set_bot_ambient(&pool, &p, true).await;
    let mut fx = Fixture::new(&pool, &p, "slack:C1").await;
    let first = fx.message(&pool, "U1", "Ann", false, "one", 60).await;
    let second = fx.message(&pool, "U2", "Bob", false, "two", 50).await;
    let judge = Arc::new(ScriptedJudge {
        decision: JudgeDecision::default(),
        calls: Arc::new(StdMutex::new(Vec::new())),
        insert_during: Some((
            pool.clone(),
            fx.conversation_db.clone(),
            "1700.9999".to_owned(),
        )),
    });
    pass(&pool, &*judge, &fx.conversation_db).await;
    assert_eq!(status_of(&pool, &first).await, "ignored");
    assert_eq!(status_of(&pool, &second).await, "ignored");
    let late: String = sqlx::query_scalar(
        r#"SELECT id FROM external_messages WHERE "providerEventId" = '1700.9999'"#,
    )
    .fetch_one(&pool)
    .await
    .expect("late row");
    assert_eq!(
        status_of(&pool, &late).await,
        "observed",
        "not decided in this pass"
    );
    assert!(
        ambient_job_at(&pool, &fx.conversation_db).await.is_some(),
        "next pass scheduled"
    );
    cleanup(&pool, &p).await;
}

/// Acceptance 11 (concurrent): two passes claim the
/// same batch; exactly one run starts.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn concurrent_passes_start_one_run() {
    let pool = connect().await;
    let p = person(&pool, "ta11").await;
    set_bot_ambient(&pool, &p, true).await;
    let mut fx = Fixture::new(&pool, &p, "slack:C1").await;
    let _a = fx.message(&pool, "U1", "Ann", false, "one", 60).await;
    let _b = fx.message(&pool, "U2", "Bob", false, "@bot help", 50).await;
    let judge = ScriptedJudge::new(JudgeDecision {
        act: true,
        reason: Some("asked".to_owned()),
        asked_by_event_id: None,
    });
    let pool_a = pool.clone();
    let pool_b = pool.clone();
    let conv_a = fx.conversation_db.clone();
    let conv_b = fx.conversation_db.clone();
    let judge_a: &dyn EngagementJudge = &*judge;
    let judge_b: &dyn EngagementJudge = &*judge;
    let (outcome_a, outcome_b) = tokio::join!(
        run_ambient(&pool_a, None, Some(judge_a), &conv_a),
        run_ambient(&pool_b, None, Some(judge_b), &conv_b),
    );
    outcome_a.expect("first pass");
    outcome_b.expect("second pass");
    assert_eq!(runs_for(&pool, &p.bot).await, 1, "one claimed run");
    cleanup(&pool, &p).await;
}

/// Acceptance 11b: a disconnected workspace ignores
/// unmirrored; an archived bot ignores mirrored; a
/// paused space holds the job.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn disconnected_archived_and_paused() {
    let pool = connect().await;
    let p = person(&pool, "ta12").await;
    set_bot_ambient(&pool, &p, true).await;
    let gone = format!("installation_{}", uniq("gone"));
    let mut fx = Fixture::new(&pool, &p, &format!("slack~{gone}:C1")).await;
    let lost = fx.message(&pool, "U1", "Ann", false, "hi", 60).await;
    let judge = ScriptedJudge::no();
    pass(&pool, &*judge, &fx.conversation_db).await;
    assert_eq!(status_of(&pool, &lost).await, "ignored");
    let mirrored: Option<String> =
        sqlx::query_scalar(r#"SELECT "threadMessageId" FROM external_messages WHERE id = $1"#)
            .bind(&lost)
            .fetch_one(&pool)
            .await
            .expect("row");
    assert!(mirrored.is_none(), "never mirrored for a gone workspace");
    // Archived bot: ignored, but mirrored.
    let mut fx2 = Fixture::new(&pool, &p, "slack:C2").await;
    let archived_msg = fx2.message(&pool, "U1", "Ann", false, "hi", 60).await;
    sqlx::query(r#"UPDATE bots SET "archivedAt" = now() WHERE id = $1"#)
        .bind(&p.bot)
        .execute(&pool)
        .await
        .expect("archive bot");
    pass(&pool, &*judge, &fx2.conversation_db).await;
    assert_eq!(status_of(&pool, &archived_msg).await, "ignored");
    let mirrored2: Option<String> =
        sqlx::query_scalar(r#"SELECT "threadMessageId" FROM external_messages WHERE id = $1"#)
            .bind(&archived_msg)
            .fetch_one(&pool)
            .await
            .expect("row");
    assert!(mirrored2.is_some(), "mirrored before the archive ignore");
    sqlx::query(r#"UPDATE bots SET "archivedAt" = NULL WHERE id = $1"#)
        .bind(&p.bot)
        .execute(&pool)
        .await
        .expect("unarchive");
    // Paused space: the job holds, nothing decided.
    let mut fx3 = Fixture::new(&pool, &p, "slack:C3").await;
    let held_msg = fx3.message(&pool, "U1", "Ann", false, "hi", 60).await;
    sqlx::query(r#"UPDATE spaces SET "pausedAt" = now() WHERE id = $1"#)
        .bind(&p.space)
        .execute(&pool)
        .await
        .expect("pause");
    let outcome = run_ambient(
        &pool,
        None,
        Some(&*judge as &dyn EngagementJudge),
        &fx3.conversation_db,
    )
    .await
    .expect("paused pass");
    assert!(
        matches!(
            outcome,
            rakazo_worker::dispatch::HandlerOutcome::Hold { .. }
        ),
        "paused space holds the job"
    );
    assert_eq!(status_of(&pool, &held_msg).await, "observed");
    cleanup(&pool, &p).await;
}

/// Acceptance 12: the model judge records its usage
/// as setup under the judge operation.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn model_judge_records_setup_usage() {
    let pool = connect().await;
    let p = person(&pool, "ta13").await;
    let judge = ModelJudge::from_env(
        pool.clone(),
        Arc::new(FakeRuntime) as Arc<dyn AgentRuntime>,
        Arc::new(rakazo_db::secrets::SecretStore::with_key(
            "test-secret-for-pg-tests-only-0123456789".to_owned(),
        )),
        &|key| match key {
            "TEAM_CHAT_JUDGE_PROVIDER" => Some("fakeprov".to_owned()),
            "TEAM_CHAT_JUDGE_MODEL" => Some("fakemodel".to_owned()),
            "PI_DEFAULT_PROVIDER" => Some("fakeprov".to_owned()),
            _ => None,
        },
    );
    let decision = judge
        .decide(JudgeCall {
            bot: rakazo_worker::team_chat_ambient::JudgeBot {
                id: p.bot.clone(),
                space_id: p.space.clone(),
                user_id: p.user.clone(),
                name: "Bot".to_owned(),
                model_provider: None,
                model_id: None,
                model_credential_id: None,
            },
            channel_id: "slack:C1".to_owned(),
            channel_name: Some("general".to_owned()),
            rules: String::new(),
            messages: vec![JudgeCallMessage {
                event_id: "1700.1001".to_owned(),
                sender_id: "U1".to_owned(),
                sender_name: "Ann".to_owned(),
                content: "@bot help".to_owned(),
            }],
        })
        .await
        .expect("judge decides");
    assert!(decision.act, "the fake runtime answered yes");
    let usage: i64 = sqlx::query_scalar(
        r#"SELECT count(*) FROM usage_records
           WHERE "spaceId" = $1 AND "operationKind" = 'setup'
             AND "operationId" LIKE 'team-chat-judge:%'"#,
    )
    .bind(&p.space)
    .fetch_one(&pool)
    .await
    .expect("usage rows");
    assert_eq!(usage, 1, "one setup usage row");
    cleanup(&pool, &p).await;
}

/// The handler itself: a queue-wrapped payload runs
/// one pass and acknowledges.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn handler_runs_one_pass_from_wrapped_payload() {
    let pool = connect().await;
    let p = person(&pool, "ta14").await;
    let mut fx = Fixture::new(&pool, &p, "slack:C1").await;
    let msg = fx.message(&pool, "U1", "Ann", false, "hi", 60).await;
    let handler = ambient_handler(pool.clone(), None, None);
    let ctx = rakazo_worker::dispatch::JobContext {
        worker_id: "test-worker".to_owned(),
        stopping: rakazo_adapters::AbortSignal::new(),
        drain: rakazo_adapters::AbortSignal::new(),
        queue: Arc::new(rakazo_worker::queue::WorkerQueue::memory()),
    };
    let job = rakazo_db::ClaimedJob {
        id: 7,
        name: "team_chat.ambient".to_owned(),
        payload: serde_json::json!({ "json": { "conversationId": fx.conversation_db } }),
        queue_name: None,
        attempts: 1,
        max_attempts: 25,
        replace_key: Some(format!("team_chat.ambient:{}", fx.conversation_db)),
        locked_by: "test-worker".to_owned(),
    };
    let outcome = handler(ctx, job).await.expect("handler runs");
    assert!(matches!(
        outcome,
        rakazo_worker::dispatch::HandlerOutcome::Ack
    ));
    assert_eq!(status_of(&pool, &msg).await, "ignored", "bot off ignores");
    cleanup(&pool, &p).await;
}
