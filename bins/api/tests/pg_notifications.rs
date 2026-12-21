//! MSG-22 acceptance: chat notices over PostgreSQL
//! (member-message alerts, snooze filtering, badges, alert
//! fan-out, token dropping on gone devices).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rakazo_api::member_notices::notify_member_message;
use rakazo_contracts::threads::{ChatAlert, ChatAlertKind};
use rakazo_db::PgJobQueue;
use rakazo_db::chat_notices::{
    BotNoticeInfo, ChatNotice, ChatNoticeSender, DeliverNoticeInput, PushMessage, PushOutcome,
    deliver_chat_notice,
};
use rakazo_db::push_registrations::{list, register};
use serde_json::Value;
use sqlx::PgPool;
use sqlx::postgres::{PgListener, PgPoolOptions};

const KEY: &str = "test-encryption-key-for-push-0123456789";

#[derive(Clone, Default)]
struct FakeSender {
    sent: Arc<Mutex<Vec<PushMessage>>>,
    outcomes: Arc<Mutex<HashMap<String, PushOutcome>>>,
}

impl FakeSender {
    fn on_token(&self, token: &str, outcome: PushOutcome) {
        self.outcomes
            .lock()
            .expect("lock")
            .insert(token.to_owned(), outcome);
    }

    fn sent(&self) -> Vec<PushMessage> {
        self.sent.lock().expect("lock").clone()
    }
}

impl ChatNoticeSender for FakeSender {
    fn send<'a>(
        &'a self,
        message: &'a PushMessage,
    ) -> rakazo_db::account_import::BoxFuture<'a, PushOutcome> {
        let outcome = self
            .outcomes
            .lock()
            .expect("lock")
            .get(&message.token)
            .cloned()
            .unwrap_or(PushOutcome::Delivered);
        self.sent.lock().expect("lock").push(message.clone());
        Box::pin(async move { outcome })
    }
}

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

async fn seed_user(pool: &PgPool, id: &str, name: &str) {
    sqlx::query(
        r#"INSERT INTO "user" (id, name, email, timezone, "updatedAt")
           VALUES ($1,$2,$3,'UTC',now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(id)
    .bind(name)
    .bind(format!("{id}@example.test"))
    .execute(pool)
    .await
    .expect("user");
}

async fn seed_org(pool: &PgPool, org: &str) {
    sqlx::query(
        r#"INSERT INTO organization (id, slug, name, "createdAt")
           VALUES ($1,$1,'Org',now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(org)
    .execute(pool)
    .await
    .expect("organization");
}

async fn seed_space(pool: &PgPool, space: &str, org: &str) {
    sqlx::query(
        r#"INSERT INTO spaces (id, "organizationId", name, "createdAt")
           VALUES ($1,$2,'Space',now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(space)
    .bind(org)
    .execute(pool)
    .await
    .expect("space");
}

async fn seed_membership(pool: &PgPool, id: &str, org: &str, user: &str, role: &str) {
    sqlx::query(
        r#"INSERT INTO member ("id", "organizationId", "userId", role, "createdAt")
           VALUES ($1,$2,$3,$4,now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(id)
    .bind(org)
    .bind(user)
    .bind(role)
    .execute(pool)
    .await
    .expect("member");
}

async fn seed_space_member(
    pool: &PgPool,
    id: &str,
    space: &str,
    org: &str,
    user: &str,
    role: &str,
) {
    sqlx::query(
        r#"INSERT INTO space_members ("id", "spaceId", "organizationId", "userId", role, "createdAt")
           VALUES ($1,$2,$3,$4,$5,now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(id)
    .bind(space)
    .bind(org)
    .bind(user)
    .bind(role)
    .execute(pool)
    .await
    .expect("space member");
}

async fn seed_bot(pool: &PgPool, bot: &str, space: &str, owner: &str, name: &str, notify: bool) {
    sqlx::query(
        r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "notifyOnFinish", "conversationMode", "updatedAt")
           VALUES ($1,$2,$3,$4,'blue',$5,'shared',now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(bot)
    .bind(space)
    .bind(owner)
    .bind(name)
    .bind(notify)
    .execute(pool)
    .await
    .expect("bot");
}

async fn seed_thread(
    pool: &PgPool,
    thread: &str,
    space: &str,
    user: &str,
    bot: Option<&str>,
    group: Option<&str>,
    member_user: Option<&str>,
) {
    sqlx::query(
        r#"INSERT INTO threads (id, "spaceId", "userId", "botId", "groupId", "memberUserId", "createdAt")
           VALUES ($1,$2,$3,$4,$5,$6,now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(thread)
    .bind(space)
    .bind(user)
    .bind(bot)
    .bind(group)
    .bind(member_user)
    .execute(pool)
    .await
    .expect("thread");
}

async fn seed_thread_read(
    pool: &PgPool,
    thread: &str,
    user: &str,
    space: &str,
    unread: bool,
    snoozed_expr: &str,
) {
    let sql = format!(
        r#"INSERT INTO thread_reads ("threadId", "userId", "spaceId", unread, "lastReadSeq", "snoozedUntil")
           VALUES ($1,$2,$3,$4,0,{snoozed_expr}) ON CONFLICT ("threadId","userId") DO NOTHING"#
    );
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(thread)
        .bind(user)
        .bind(space)
        .bind(unread)
        .execute(pool)
        .await
        .expect("thread read");
}

async fn seed_session(pool: &PgPool, id: &str, user: &str, expires_hours: i64) {
    sqlx::query(
        r#"INSERT INTO "session" (id, "userId", token, "expiresAt", "updatedAt")
           VALUES ($1,$2,$3, now() + make_interval(hours => $4), now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(id)
    .bind(user)
    .bind(format!("tok-{id}"))
    .bind(expires_hours as i32)
    .execute(pool)
    .await
    .expect("session");
}

struct Fx {
    org: String,
    org2: String,
    space: String,
    space2: String,
    space_guest: String,
    author: String,
    peer: String,
    snoozer: String,
    bot: String,
    thread: String,
}

async fn setup(pool: &PgPool, tag: &str) -> Fx {
    let run = uniq(tag);
    let fx = Fx {
        org: format!("org_{run}"),
        org2: format!("org2_{run}"),
        space: format!("space_{run}"),
        space2: format!("space2_{run}"),
        space_guest: format!("spaceg_{run}"),
        author: format!("author_{run}"),
        peer: format!("peer_{run}"),
        snoozer: format!("snoozer_{run}"),
        bot: format!("bot_{run}"),
        thread: format!("thread_{run}"),
    };
    seed_org(pool, &fx.org).await;
    seed_org(pool, &fx.org2).await;
    seed_space(pool, &fx.space, &fx.org).await;
    seed_space(pool, &fx.space2, &fx.org).await;
    seed_space(pool, &fx.space_guest, &fx.org2).await;
    for (user, name) in [
        (&fx.author, "Alice Author"),
        (&fx.peer, "Pat Peer"),
        (&fx.snoozer, "Sam Snooze"),
    ] {
        seed_user(pool, user, name).await;
        seed_membership(pool, &format!("m_{user}"), &fx.org, user, "owner").await;
        seed_space_member(
            pool,
            &format!("sm_{user}"),
            &fx.space,
            &fx.org,
            user,
            "member",
        )
        .await;
        seed_space_member(
            pool,
            &format!("sm2_{user}"),
            &fx.space2,
            &fx.org,
            user,
            "member",
        )
        .await;
    }
    // The author is also a guest in the second org's space; the
    // peer's badge counts it, the author's own org2 rows do not
    // leak into the peer's home-org count beyond the guest rule.
    seed_membership(
        pool,
        &format!("mg_{}", fx.peer),
        &fx.org2,
        &fx.peer,
        "guest",
    )
    .await;
    seed_space_member(
        pool,
        &format!("smg_{}", fx.peer),
        &fx.space_guest,
        &fx.org2,
        &fx.peer,
        "guest",
    )
    .await;
    seed_bot(pool, &fx.bot, &fx.space, &fx.author, "Helper Bot", true).await;
    seed_thread(
        pool,
        &fx.thread,
        &fx.space,
        &fx.author,
        Some(&fx.bot),
        None,
        None,
    )
    .await;
    fx
}

async fn register_device(pool: &PgPool, user: &str, session: &str, token: &str, hours: i64) {
    seed_session(pool, session, user, hours).await;
    register(pool, KEY, user, session, token, false)
        .await
        .expect("register device");
}

async fn next_envelope(listener: &mut PgListener) -> Value {
    let note = tokio::time::timeout(Duration::from_secs(10), listener.recv())
        .await
        .expect("alert within timeout")
        .expect("notification");
    serde_json::from_str(note.payload()).expect("envelope json")
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn member_message_pushes_peers_with_badge_and_alert() {
    let pool = connect().await;
    let fx = setup(&pool, "member").await;
    // Unread chats in the home org and in the guest-shared space:
    // the badge counts all three.
    seed_bot(
        &pool,
        &format!("b2_{}", fx.space),
        &fx.space2,
        &fx.author,
        "Second",
        true,
    )
    .await;
    let thread2 = format!("t2_{}", fx.space2);
    seed_thread(
        &pool,
        &thread2,
        &fx.space2,
        &fx.author,
        Some(&format!("b2_{}", fx.space)),
        None,
        None,
    )
    .await;
    seed_bot(
        &pool,
        &format!("bg_{}", fx.space_guest),
        &fx.space_guest,
        &fx.author,
        "Guest",
        true,
    )
    .await;
    let thread_guest = format!("tg_{}", fx.space_guest);
    seed_thread(
        &pool,
        &thread_guest,
        &fx.space_guest,
        &fx.author,
        Some(&format!("bg_{}", fx.space_guest)),
        None,
        None,
    )
    .await;
    seed_thread_read(&pool, &fx.thread, &fx.peer, &fx.space, true, "NULL").await;
    seed_thread_read(&pool, &thread2, &fx.peer, &fx.space2, true, "NULL").await;
    seed_thread_read(
        &pool,
        &thread_guest,
        &fx.peer,
        &fx.space_guest,
        true,
        "NULL",
    )
    .await;
    seed_thread_read(
        &pool,
        &fx.thread,
        &fx.snoozer,
        &fx.space,
        true,
        "now() + interval '1 hour'",
    )
    .await;
    let peer_token = format!("ExponentPushToken[peer-{}]", uniq("t"));
    let snoozer_token = format!("ExponentPushToken[snooze-{}]", uniq("t"));
    register_device(
        &pool,
        &fx.peer,
        &format!("sess_p_{}", fx.peer),
        &peer_token,
        24,
    )
    .await;
    register_device(
        &pool,
        &fx.snoozer,
        &format!("sess_s_{}", fx.snoozer),
        &snoozer_token,
        24,
    )
    .await;

    let mut listener = PgListener::connect_with(&pool).await.expect("listener");
    listener.listen("rakazo_events").await.expect("listen");

    let fake = FakeSender::default();
    notify_member_message(
        &pool,
        KEY,
        &fake,
        &fx.space,
        &fx.thread,
        &fx.author,
        "**deploy** finished",
        Some("msg_1"),
    )
    .await
    .expect("notify");

    let sent = fake.sent();
    assert_eq!(sent.len(), 1, "only the peer's device is pushed: {sent:?}");
    let message = &sent[0];
    assert_eq!(message.token, peer_token);
    assert_eq!(message.kind, ChatAlertKind::Completion);
    assert_eq!(message.title, "Helper Bot");
    assert_eq!(message.body, "Alice Author: deploy finished");
    assert_eq!(message.message_id.as_deref(), Some("msg_1"));
    assert_eq!(message.badge, Some(3));
    assert!(!message.urgent);
    assert!(!message.sound);
    assert_eq!(
        message.sender.as_ref().map(|sender| sender.name.as_str()),
        Some("Helper Bot")
    );
    assert_eq!(
        message.sender.as_ref().map(|sender| sender.bot_id.as_str()),
        Some(fx.bot.as_str())
    );

    let envelope = next_envelope(&mut listener).await;
    assert_eq!(
        envelope.get("topic").and_then(Value::as_str),
        Some(format!("chat-alerts:{}", fx.peer).as_str())
    );
    let payload: ChatAlert = serde_json::from_str(
        envelope
            .get("payload")
            .and_then(Value::as_str)
            .expect("payload"),
    )
    .expect("alert json");
    assert_eq!(payload.kind, ChatAlertKind::Completion);
    assert_eq!(payload.title, "Helper Bot");
    assert_eq!(payload.body, "Alice Author: deploy finished");
    assert_eq!(payload.space_id, fx.space);
    assert_eq!(payload.bot_id, fx.bot);
    assert_eq!(payload.thread_id, fx.thread);
    assert_eq!(payload.group_id, None);
    assert_eq!(payload.external_conversation_id, None);
    // The snoozing member hears nothing at all.
    let extra = tokio::time::timeout(Duration::from_millis(500), listener.recv()).await;
    assert!(extra.is_err(), "snoozed member must not be alerted");
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn member_message_skips_private_chats_and_quiet_bots() {
    let pool = connect().await;
    let fx = setup(&pool, "skip").await;
    let private_thread = format!("priv_{}", fx.thread);
    // A member thread pairs memberUserId with memberBotId and
    // carries no botId of its own (threads_member_pair_chk).
    sqlx::query(
        r#"INSERT INTO threads (id, "spaceId", "userId", "memberBotId", "memberUserId", "createdAt")
           VALUES ($1,$2,$3,$4,$5,now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&private_thread)
    .bind(&fx.space)
    .bind(&fx.author)
    .bind(&fx.bot)
    .bind(&fx.peer)
    .execute(&pool)
    .await
    .expect("private thread");
    let quiet_bot = format!("quiet_{}", fx.bot);
    seed_bot(&pool, &quiet_bot, &fx.space, &fx.author, "Quiet", false).await;
    let quiet_thread = format!("qt_{}", fx.thread);
    seed_thread(
        &pool,
        &quiet_thread,
        &fx.space,
        &fx.author,
        Some(&quiet_bot),
        None,
        None,
    )
    .await;
    register_device(
        &pool,
        &fx.peer,
        &format!("sess_p_{}", fx.peer),
        "ExponentPushToken[peer]",
        24,
    )
    .await;

    let fake = FakeSender::default();
    for thread in [&private_thread, &quiet_thread] {
        notify_member_message(
            &pool, KEY, &fake, &fx.space, thread, &fx.author, "hello", None,
        )
        .await
        .expect("notify");
    }
    assert!(fake.sent().is_empty(), "nothing pushed: {:?}", fake.sent());
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn group_message_uses_group_name_and_first_member_bot() {
    let pool = connect().await;
    let fx = setup(&pool, "group").await;
    let group = format!("grp_{}", fx.space);
    sqlx::query(
        r#"INSERT INTO chat_groups (id, "spaceId", "userId", name, pinned, "createdAt", "updatedAt")
           VALUES ($1,$2,$3,'Helpers',false,now(),now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&group)
    .bind(&fx.space)
    .bind(&fx.author)
    .execute(&pool)
    .await
    .expect("group");
    let bot_b = format!("gb_{}", fx.bot);
    seed_bot(&pool, &bot_b, &fx.space, &fx.author, "Second Bot", false).await;
    for (id, bot, when) in [
        (
            format!("gm1_{group}"),
            fx.bot.clone(),
            "now() - interval '2 hours'",
        ),
        (
            format!("gm2_{group}"),
            bot_b.clone(),
            "now() - interval '1 hour'",
        ),
    ] {
        let sql = format!(
            r#"INSERT INTO chat_group_members (id, "groupId", "botId", "createdAt")
               VALUES ($1,$2,$3,{when}) ON CONFLICT (id) DO NOTHING"#
        );
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(id)
            .bind(&group)
            .bind(bot)
            .execute(&pool)
            .await
            .expect("group member");
    }
    let thread = format!("gt_{}", fx.thread);
    seed_thread(
        &pool,
        &thread,
        &fx.space,
        &fx.author,
        None,
        Some(&group),
        None,
    )
    .await;
    register_device(
        &pool,
        &fx.peer,
        &format!("sess_p_{}", fx.peer),
        "ExponentPushToken[peer]",
        24,
    )
    .await;

    let fake = FakeSender::default();
    notify_member_message(
        &pool,
        KEY,
        &fake,
        &fx.space,
        &thread,
        &fx.author,
        "standup notes",
        None,
    )
    .await
    .expect("notify");
    let sent = fake.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].title, "Helpers");
    assert_eq!(sent[0].bot_id, fx.bot, "the first member bot speaks");
    assert_eq!(sent[0].group_id.as_deref(), Some(group.as_str()));
    assert_eq!(sent[0].sender, None, "groups carry no sender identity");
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn external_thread_strips_message_id_and_only_help_alerts_carry_it() {
    let pool = connect().await;
    let fx = setup(&pool, "ext").await;
    register_device(
        &pool,
        &fx.peer,
        &format!("sess_p_{}", fx.peer),
        "ExponentPushToken[peer]",
        24,
    )
    .await;
    sqlx::query(r#"UPDATE "user" SET "notificationSounds" = true WHERE id = $1"#)
        .bind(&fx.peer)
        .execute(&pool)
        .await
        .expect("sound pref");
    let mut listener = PgListener::connect_with(&pool).await.expect("listener");
    listener.listen("rakazo_events").await.expect("listen");

    let fake = FakeSender::default();
    deliver_chat_notice(
        &pool,
        KEY,
        Some(&fake),
        DeliverNoticeInput {
            space_id: fx.space.clone(),
            recipients: vec![fx.peer.clone()],
            notice: ChatNotice {
                kind: ChatAlertKind::Help,
                title: "Question".to_owned(),
                body: "Which one?".to_owned(),
                bot_id: fx.bot.clone(),
                thread_id: fx.thread.clone(),
                message_id: Some("msg_ext".to_owned()),
                run_id: None,
            },
            group_id: None,
            external_conversation_id: Some("ext_conv_1".to_owned()),
            bot: Some(BotNoticeInfo {
                id: fx.bot.clone(),
                name: "Helper Bot".to_owned(),
            }),
            retry_on_failure: false,
        },
    )
    .await
    .expect("deliver help");

    let sent = fake.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(
        sent[0].message_id, None,
        "external threads drop the message id"
    );
    assert!(sent[0].urgent, "help needs attention");
    assert!(
        sent[0].sound,
        "urgent pushes sound when the preference allows"
    );
    let envelope = next_envelope(&mut listener).await;
    let payload: ChatAlert = serde_json::from_str(
        envelope
            .get("payload")
            .and_then(Value::as_str)
            .expect("payload"),
    )
    .expect("alert json");
    assert_eq!(
        payload.external_conversation_id.as_deref(),
        Some("ext_conv_1")
    );
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn gone_device_drops_its_token() {
    let pool = connect().await;
    let fx = setup(&pool, "gone").await;
    let token = "ExponentPushToken[gone]";
    register_device(&pool, &fx.peer, &format!("sess_p_{}", fx.peer), token, 24).await;
    let fake = FakeSender::default();
    fake.on_token(token, PushOutcome::DeviceGone);
    notify_member_message(
        &pool, KEY, &fake, &fx.space, &fx.thread, &fx.author, "hello", None,
    )
    .await
    .expect("notify");
    assert_eq!(fake.sent().len(), 1);
    let devices = list(&pool, KEY, &fx.peer).await.expect("list");
    assert!(devices.is_empty(), "gone token removed: {devices:?}");
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn expired_session_devices_are_skipped_and_ended() {
    let pool = connect().await;
    let fx = setup(&pool, "expired").await;
    let session = format!("sess_x_{}", fx.peer);
    register_device(&pool, &fx.peer, &session, "ExponentPushToken[old]", 24).await;
    sqlx::query(r#"UPDATE "session" SET "expiresAt" = now() - interval '1 hour' WHERE id = $1"#)
        .bind(&session)
        .execute(&pool)
        .await
        .expect("expire session");
    let fake = FakeSender::default();
    notify_member_message(
        &pool, KEY, &fake, &fx.space, &fx.thread, &fx.author, "hello", None,
    )
    .await
    .expect("notify");
    assert!(fake.sent().is_empty(), "expired session gets no push");
    let devices = list(&pool, KEY, &fx.peer).await.expect("list");
    assert!(
        devices.is_empty(),
        "expired session registrations ended: {devices:?}"
    );
}
