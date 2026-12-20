//! MSG-10 acceptance 1-16: direct intake, owner commands,
//! link codes and receipts over PG. Cases 1-8 and 12-15
//! are the plan's; 9-11 and 16 cover the turn and receipt
//! rules the plan numbers there.

use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use rakazo_adapters::messaging_rest::Receipt;
use rakazo_adapters::messaging_twa::{MessagingInboundAttachment, MessagingInboundMessage};
use rakazo_adapters::object_storage::BoxFuture;
use rakazo_api::messaging_direct::MessagingDirectState;
use rakazo_api::messaging_receipts::{MessagingReceipts, ReceiptSender};
use rakazo_auth::content_rows::{ContentKeyRing, MasterKey};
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
    rakazo_db::PgJobQueue::new(pool.clone())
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

/// One person: org+space+user+bot+shared thread+identity.
struct Person {
    space: String,
    user: String,
    bot: String,
    thread: String,
    identity: String,
    address: String,
}

async fn person(pool: &PgPool, tag: &str, mode: &str) -> Person {
    let run = uniq(tag);
    let space = format!("space_{run}");
    let user = format!("user_{run}");
    let bot = format!("bot_{run}");
    let thread = format!("thread_{run}");
    let identity = format!("identity_{run}");
    let address = format!("addr_{run}");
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
        r#"INSERT INTO "user" (id, name, email, "updatedAt") VALUES ($1,$2,$3,now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&user)
    .bind("Ann")
    .bind(format!("{user}@example.invalid"))
    .execute(pool)
    .await
    .expect("user");
    sqlx::query(
        r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "updatedAt")
           VALUES ($1,$2,$3,'Bot','blue',$4,now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&bot)
    .bind(&space)
    .bind(&user)
    .bind(mode)
    .execute(pool)
    .await
    .expect("bot");
    sqlx::query(
        r#"INSERT INTO threads (id, "spaceId", "botId", "userId", "nextMessageSeq")
           VALUES ($1,$2,$3,$4,2) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&thread)
    .bind(&space)
    .bind(&bot)
    .bind(&user)
    .execute(pool)
    .await
    .expect("shared thread");
    sqlx::query(
        r#"INSERT INTO messaging_identities (id, provider, address, "userId", "spaceId", "botId", "createdAt", "updatedAt")
           VALUES ($1,'telegram',$2,$3,$4,$5,now(),now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&identity)
    .bind(&address)
    .bind(&user)
    .bind(&space)
    .bind(&bot)
    .execute(pool)
    .await
    .expect("identity");
    Person {
        space,
        user,
        bot,
        thread,
        identity,
        address,
    }
}

/// Membership rows for a private bot's member (space_members
/// needs its member row in the same organization).
async fn seed_member(pool: &PgPool, p: &Person) {
    let run = uniq("mem");
    sqlx::query(
        r#"INSERT INTO member (id, "organizationId", "userId", role, "createdAt")
           VALUES ($1,$2,$3,'member',now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&run)
    .bind(&p.space)
    .bind(&p.user)
    .execute(pool)
    .await
    .expect("member");
    sqlx::query(
        r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", role, "createdAt")
           VALUES ($1,$2,$2,$3,'member',now())
           ON CONFLICT ("spaceId", "userId") DO NOTHING"#,
    )
    .bind(format!("sm_{run}"))
    .bind(&p.space)
    .bind(&p.user)
    .execute(pool)
    .await
    .expect("space member");
}

#[derive(Default)]
struct FakeReceipts {
    calls: StdMutex<Vec<(String, String, Receipt)>>,
}

impl ReceiptSender for FakeReceipts {
    fn acknowledge<'a>(
        &'a self,
        thread_id: &'a str,
        handle: &'a str,
        receipt: Receipt,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            self.calls
                .lock()
                .unwrap()
                .push((thread_id.to_owned(), handle.to_owned(), receipt));
            Ok(())
        })
    }
}

fn state(pool: &PgPool, open_signup: bool) -> (Arc<MessagingDirectState>, Arc<FakeReceipts>) {
    state_with_ring(pool, open_signup, None)
}

fn state_with_ring(
    pool: &PgPool,
    open_signup: bool,
    ring: Option<Arc<ContentKeyRing>>,
) -> (Arc<MessagingDirectState>, Arc<FakeReceipts>) {
    let fake = Arc::new(FakeReceipts::default());
    let receipts = Arc::new(MessagingReceipts::with_reaction_delay(
        fake.clone(),
        Duration::from_millis(60),
    ));
    (
        Arc::new(MessagingDirectState::new(
            pool.clone(),
            ring,
            receipts,
            None,
            open_signup,
        )),
        fake,
    )
}

fn ring() -> Arc<ContentKeyRing> {
    let mut material = vec![0u8; 32];
    getrandom::fill(&mut material).expect("fixture key material");
    Arc::new(ContentKeyRing::new(vec![MasterKey {
        id: "test".to_owned(),
        key: material,
    }]))
}

fn event(p: &Person, handle: &str, content: &str) -> MessagingInboundMessage {
    MessagingInboundMessage {
        provider: "telegram".to_owned(),
        from: p.address.clone(),
        from_label: Some("Ann".to_owned()),
        handle: handle.to_owned(),
        thread_id: format!("telegram:{}", p.address),
        content: content.to_owned(),
        sent_at_secs: Some(Utc::now().timestamp()),
        is_direct: true,
        ..Default::default()
    }
}

async fn count(pool: &PgPool, sql: &'static str, bind: &str) -> i64 {
    sqlx::query_scalar::<_, i64>(sql)
        .bind(bind)
        .fetch_one(pool)
        .await
        .expect("count query")
}

async fn thread_messages(pool: &PgPool, thread_id: &str) -> i64 {
    count(
        pool,
        r#"SELECT COUNT(*) FROM messages WHERE "threadId" = $1"#,
        thread_id,
    )
    .await
}

async fn identity_inbound(
    pool: &PgPool,
    identity_id: &str,
) -> (i32, Option<DateTime<Utc>>, Option<String>) {
    let row: (i32, Option<chrono::NaiveDateTime>, Option<String>) = sqlx::query_as(
        r#"SELECT "outboundSinceInbound", "lastInboundAt", "dmThreadId"
           FROM messaging_identities WHERE id = $1"#,
    )
    .bind(identity_id)
    .fetch_one(pool)
    .await
    .expect("identity row");
    (row.0, row.1.map(|naive| naive.and_utc()), row.2)
}

#[tokio::test]
#[ignore]
async fn drops_write_nothing() {
    let pool = connect().await;
    let (state, _) = state(&pool, false);

    // Unknown sender, signup closed.
    let stranger = Person {
        space: "x".into(),
        user: "x".into(),
        bot: "x".into(),
        thread: "x".into(),
        identity: "x".into(),
        address: format!("addr_{}", uniq("stranger")),
    };
    let before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM messaging_identities")
        .fetch_one(&pool)
        .await
        .unwrap();
    state
        .handle_direct(&event(&stranger, "h-unknown", "hello"))
        .await
        .expect("unknown sender answered");
    let after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM messaging_identities")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(before, after);

    // Deactivated person.
    let p = person(&pool, "deact", "shared").await;
    sqlx::query(r#"UPDATE "user" SET "deactivatedAt" = now() WHERE id = $1"#)
        .bind(&p.user)
        .execute(&pool)
        .await
        .expect("deactivate");
    state
        .handle_direct(&event(&p, "h-deact", "hello"))
        .await
        .expect("deactivated answered");
    assert_eq!(thread_messages(&pool, &p.thread).await, 0);
    let (since, _, _) = identity_inbound(&pool, &p.identity).await;
    assert_eq!(since, 0);

    // Paused space.
    let p = person(&pool, "paused", "shared").await;
    sqlx::query(r#"UPDATE spaces SET "pausedAt" = now() WHERE id = $1"#)
        .bind(&p.space)
        .execute(&pool)
        .await
        .expect("pause");
    state
        .handle_direct(&event(&p, "h-paused", "hello"))
        .await
        .expect("paused answered");
    assert_eq!(thread_messages(&pool, &p.thread).await, 0);

    // Another space's installation.
    let p = person(&pool, "inst", "shared").await;
    let mut ev = event(&p, "h-inst", "hello");
    ev.installation_space_id = Some("space-elsewhere".to_owned());
    state
        .handle_direct(&ev)
        .await
        .expect("installation answered");
    assert_eq!(thread_messages(&pool, &p.thread).await, 0);
    let (_, inbound_at, _) = identity_inbound(&pool, &p.identity).await;
    assert!(inbound_at.is_none(), "dropped before the touch");
}

#[tokio::test]
#[ignore]
async fn private_bot_member_thread_only() {
    let pool = connect().await;
    let (state, _) = state(&pool, false);

    // A member's message lands in their own thread only.
    let p = person(&pool, "priv", "private").await;
    seed_member(&pool, &p).await;
    state
        .handle_direct(&event(&p, "h-priv", "hello member"))
        .await
        .expect("member message");
    let member_thread: String = sqlx::query_scalar(
        r#"SELECT id FROM threads WHERE "memberBotId" = $1 AND "memberUserId" = $2"#,
    )
    .bind(&p.bot)
    .bind(&p.user)
    .fetch_one(&pool)
    .await
    .expect("member thread");
    assert_eq!(thread_messages(&pool, &member_thread).await, 1);
    assert_eq!(thread_messages(&pool, &p.thread).await, 0);

    // A former member writes nothing (the claim refuses and
    // the retry resolves the same chat: failure to platform).
    let p = person(&pool, "former", "private").await;
    let result = state.handle_direct(&event(&p, "h-former", "hello?")).await;
    assert!(result.is_err(), "former member must fail, got {result:?}");
    assert_eq!(thread_messages(&pool, &p.thread).await, 0);
    let member_messages: i64 = sqlx::query_scalar(
        r#"SELECT COUNT(*) FROM messages m JOIN threads t ON t.id = m."threadId"
           WHERE t."memberBotId" = $1 AND t."memberUserId" = $2"#,
    )
    .bind(&p.bot)
    .bind(&p.user)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(member_messages, 0);
}

async fn seed_invite(
    pool: &PgPool,
    p: &Person,
    key_identity: &str,
    status: &str,
    created_secs_ago: i64,
    later_note: bool,
) -> String {
    let run = uniq("chan");
    let channel = format!("channel_{run}");
    sqlx::query(
        r#"INSERT INTO messaging_channels (id, "threadId", provider, "createdAt", "updatedAt")
           VALUES ($1,$2,'telegram',now(),now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&channel)
    .bind(format!("telegram:grp-{run}"))
    .execute(pool)
    .await
    .expect("channel");
    let membership = format!("membership_{run}");
    sqlx::query(
        r#"INSERT INTO messaging_channel_members (id, "channelId", address, "identityId", status, "createdAt", "updatedAt")
           VALUES ($1,$2,$3,$4,'invited',now(),now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&membership)
    .bind(&channel)
    .bind(&p.address)
    .bind(&p.identity)
    .execute(pool)
    .await
    .expect("membership");
    let created_at = Utc::now() - chrono::Duration::seconds(created_secs_ago);
    sqlx::query(
        r#"INSERT INTO messaging_outbound
             (id, "idempotencyKey", kind, "identityId", body, status, "providerHandle", "createdAt", "updatedAt")
           VALUES ($1,$2,'dm',$3,'join us?',$4,'ph-1',$5,$5)
           ON CONFLICT ("idempotencyKey") DO NOTHING"#,
    )
    .bind(format!("out_{run}"))
    .bind(format!("invite:{channel}:{key_identity}"))
    .bind(&p.identity)
    .bind(status)
    .bind(created_at)
    .execute(pool)
    .await
    .expect("invite prompt");
    if later_note {
        sqlx::query(
            r#"INSERT INTO messaging_outbound
                 (id, "idempotencyKey", kind, "identityId", body, status, "providerHandle", "createdAt", "updatedAt")
               VALUES ($1,$2,'dm',$3,'also this','sent','ph-2',$4,$4)
               ON CONFLICT ("idempotencyKey") DO NOTHING"#,
        )
        .bind(format!("out2_{run}"))
        .bind(format!("note:{run}"))
        .bind(&p.identity)
        .bind(Utc::now() + chrono::Duration::seconds(5))
        .execute(pool)
        .await
        .expect("later note");
    }
    membership
}

async fn membership_status(pool: &PgPool, membership_id: &str) -> String {
    sqlx::query_scalar(r#"SELECT status FROM messaging_channel_members WHERE id = $1"#)
        .bind(membership_id)
        .fetch_one(pool)
        .await
        .expect("membership status")
}

#[tokio::test]
#[ignore]
async fn yes_answers_only_the_newest_prompt() {
    let pool = connect().await;
    let (state, _) = state(&pool, false);

    // Happy path: the invitation is approved (C5, C6).
    let p = person(&pool, "yes", "shared").await;
    let membership = seed_invite(&pool, &p, &p.identity.clone(), "sent", 60, false).await;
    state
        .handle_direct(&event(&p, "h-yes", "YES"))
        .await
        .expect("yes");
    assert_eq!(membership_status(&pool, &membership).await, "approved");
    let confirmation: String =
        sqlx::query_scalar(r#"SELECT body FROM messaging_outbound WHERE "idempotencyKey" = $1"#)
            .bind(format!("command:approve:{membership}"))
            .fetch_one(&pool)
            .await
            .expect("confirmation row");
    assert_eq!(
        confirmation,
        "You're in. Your agent will now see and reply to that group."
    );
    assert_eq!(thread_messages(&pool, &p.thread).await, 0);

    // A later bot message is the newest prompt: ordinary.
    let p = person(&pool, "yeslate", "shared").await;
    let membership = seed_invite(&pool, &p, &p.identity.clone(), "sent", 60, true).await;
    state
        .handle_direct(&event(&p, "h-yeslate", "YES"))
        .await
        .expect("yes late");
    assert_eq!(membership_status(&pool, &membership).await, "invited");
    assert_eq!(thread_messages(&pool, &p.thread).await, 1);

    // Not delivered (still pending): ordinary.
    let p = person(&pool, "yespend", "shared").await;
    let membership = seed_invite(&pool, &p, &p.identity.clone(), "pending", 60, false).await;
    state
        .handle_direct(&event(&p, "h-yespend", "YES"))
        .await
        .expect("yes pending");
    assert_eq!(membership_status(&pool, &membership).await, "invited");
    assert_eq!(thread_messages(&pool, &p.thread).await, 1);

    // Older than 24 h: ordinary.
    let p = person(&pool, "yesold", "shared").await;
    let membership = seed_invite(&pool, &p, &p.identity.clone(), "sent", 25 * 3600, false).await;
    state
        .handle_direct(&event(&p, "h-yesold", "YES"))
        .await
        .expect("yes old");
    assert_eq!(membership_status(&pool, &membership).await, "invited");
    assert_eq!(thread_messages(&pool, &p.thread).await, 1);

    // Another identity's invitation: ordinary.
    let p = person(&pool, "yesother", "shared").await;
    let membership = seed_invite(&pool, &p, "identity-someone-else", "sent", 60, false).await;
    state
        .handle_direct(&event(&p, "h-yesother", "YES"))
        .await
        .expect("yes other");
    assert_eq!(membership_status(&pool, &membership).await, "invited");
    assert_eq!(thread_messages(&pool, &p.thread).await, 1);
}

#[tokio::test]
#[ignore]
async fn yes_connection_cross_space_gate() {
    let pool = connect().await;
    let (state, _) = state(&pool, false);

    // Cross-space with the rule off: nothing changes (C7).
    let target = person(&pool, "ctarget", "shared").await;
    let requester = person(&pool, "creq", "shared").await;
    sqlx::query(r#"UPDATE bots SET "crossSpaceCommunication" = false WHERE id = ANY($1)"#)
        .bind([&target.bot, &requester.bot])
        .execute(&pool)
        .await
        .expect("cross-space off");
    let run = uniq("conn");
    let connection = format!("connection_{run}");
    sqlx::query(
        r#"INSERT INTO agent_connections (id, "requesterBotId", "targetBotId", status, "createdAt", "updatedAt")
           VALUES ($1,$2,$3,'pending',now(),now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&connection)
    .bind(&requester.bot)
    .bind(&target.bot)
    .execute(&pool)
    .await
    .expect("connection");
    sqlx::query(
        r#"INSERT INTO messaging_outbound
             (id, "idempotencyKey", kind, "identityId", body, status, "providerHandle", "createdAt", "updatedAt")
           VALUES ($1,$2,'dm',$3,'connect?','sent','ph-c',now(),now())
           ON CONFLICT ("idempotencyKey") DO NOTHING"#,
    )
    .bind(format!("outc_{run}"))
    .bind(format!("connect:{}:{}", requester.bot, target.bot))
    .bind(&target.identity)
    .execute(&pool)
    .await
    .expect("connect prompt");
    state
        .handle_direct(&event(&target, "h-conn", "YES"))
        .await
        .expect("yes connection");
    let status: String = sqlx::query_scalar("SELECT status FROM agent_connections WHERE id = $1")
        .bind(&connection)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(status, "pending");
    let confirmations: i64 = sqlx::query_scalar(
        r#"SELECT COUNT(*) FROM messaging_outbound WHERE "idempotencyKey" = $1"#,
    )
    .bind(format!("command:approve:{connection}"))
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(confirmations, 0);

    // Same space: approved, both confirmations recorded.
    let p = person(&pool, "csame", "shared").await;
    let other_bot = format!("bot_other_{}", uniq("b"));
    sqlx::query(
        r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "updatedAt")
           VALUES ($1,$2,$3,'Other','red','shared',now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&other_bot)
    .bind(&p.space)
    .bind(&p.user)
    .execute(&pool)
    .await
    .expect("other bot");
    sqlx::query(
        r#"INSERT INTO threads (id, "spaceId", "botId", "userId", "nextMessageSeq")
           VALUES ($1,$2,$3,$4,2) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(format!("thread_other_{}", uniq("t")))
    .bind(&p.space)
    .bind(&other_bot)
    .bind(&p.user)
    .execute(&pool)
    .await
    .expect("other thread");
    let other_identity = format!("identity_other_{}", uniq("i"));
    sqlx::query(
        r#"INSERT INTO messaging_identities (id, provider, address, "userId", "spaceId", "botId", "createdAt", "updatedAt")
           VALUES ($1,'telegram',$2,$3,$4,$5,now(),now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&other_identity)
    .bind(format!("addr_other_{}", uniq("a")))
    .bind(&p.user)
    .bind(&p.space)
    .bind(&other_bot)
    .execute(&pool)
    .await
    .expect("requester identity");
    let connection2 = format!("connection_same_{}", uniq("c"));
    sqlx::query(
        r#"INSERT INTO agent_connections (id, "requesterBotId", "targetBotId", status, "createdAt", "updatedAt")
           VALUES ($1,$2,$3,'pending',now(),now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&connection2)
    .bind(&other_bot)
    .bind(&p.bot)
    .execute(&pool)
    .await
    .expect("same-space connection");
    sqlx::query(
        r#"INSERT INTO messaging_outbound
             (id, "idempotencyKey", kind, "identityId", body, status, "providerHandle", "createdAt", "updatedAt")
           VALUES ($1,$2,'dm',$3,'connect?','sent','ph-c2',now(),now())
           ON CONFLICT ("idempotencyKey") DO NOTHING"#,
    )
    .bind(format!("outcs_{}", uniq("o")))
    .bind(format!("connect:{other_bot}:{}", p.bot))
    .bind(&p.identity)
    .execute(&pool)
    .await
    .expect("same-space prompt");
    state
        .handle_direct(&event(&p, "h-conn2", "YES"))
        .await
        .expect("yes same space");
    let status: String = sqlx::query_scalar("SELECT status FROM agent_connections WHERE id = $1")
        .bind(&connection2)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(status, "approved");
    for key in [
        format!("command:approve:{connection2}"),
        format!("command:connected:{connection2}"),
    ] {
        let present: i64 = sqlx::query_scalar(
            r#"SELECT COUNT(*) FROM messaging_outbound WHERE "idempotencyKey" = $1"#,
        )
        .bind(&key)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(present, 1, "confirmation {key}");
    }
}

#[tokio::test]
#[ignore]
async fn yes_redelivered_after_release_is_ordinary() {
    let pool = connect().await;
    let (state, _) = state(&pool, false);
    let p = person(&pool, "release", "shared").await;
    let membership = seed_invite(&pool, &p, &p.identity.clone(), "sent", 60, false).await;
    sqlx::query(
        r#"UPDATE messaging_identities
           SET "outboundSinceInbound" = 200, "capReleaseHandle" = 'h-rel'
           WHERE id = $1"#,
    )
    .bind(&p.identity)
    .execute(&pool)
    .await
    .expect("cap state");
    state
        .handle_direct(&event(&p, "h-rel", "YES"))
        .await
        .expect("yes redelivered");
    assert_eq!(membership_status(&pool, &membership).await, "invited");
    assert_eq!(thread_messages(&pool, &p.thread).await, 1);
}

fn fresh_code(tag: char) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{tag}{:07}", nanos % 10_000_000)
}

async fn seed_link_code(pool: &PgPool, p: &Person, code: &str, expired: bool) -> String {
    let run = uniq("code");
    let id = format!("linkcode_{run}");
    let expires_at = if expired {
        Utc::now() - chrono::Duration::seconds(60)
    } else {
        Utc::now() + chrono::Duration::minutes(5)
    };
    sqlx::query(
        r#"INSERT INTO messaging_link_codes (id, code, "userId", "spaceId", "botId", "expiresAt", "createdAt")
           VALUES ($1,$2,$3,$4,$5,$6,now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&id)
    .bind(code)
    .bind(&p.user)
    .bind(&p.space)
    .bind(&p.bot)
    .bind(expires_at)
    .execute(pool)
    .await
    .expect("link code");
    id
}

#[tokio::test]
#[ignore]
async fn link_code_cases() {
    let pool = connect().await;
    let (state, _) = state(&pool, false);

    // Valid code from an unknown sender binds the address (C3).
    // The owner has linked nothing yet: no identity row.
    let owner = person(&pool, "linkown", "shared").await;
    sqlx::query(r#"DELETE FROM messaging_identities WHERE id = $1"#)
        .bind(&owner.identity)
        .execute(&pool)
        .await
        .expect("unlink owner seed");
    let code = fresh_code('K');
    let code_id = seed_link_code(&pool, &owner, &code, false).await;
    let dashed = format!("{}-{}", &code[..4], &code[4..]);
    let mut ev = event(&owner, "h-code", &dashed);
    ev.from = format!("addr_new_{}", uniq("n"));
    state.handle_direct(&ev).await.expect("redeem");
    let bound: Option<(String, String)> =
        sqlx::query_as(r#"SELECT "userId", "botId" FROM messaging_identities WHERE address = $1"#)
            .bind(&ev.from)
            .fetch_optional(&pool)
            .await
            .unwrap();
    assert_eq!(bound, Some((owner.user.clone(), owner.bot.clone())));
    let confirmation: String =
        sqlx::query_scalar(r#"SELECT body FROM messaging_outbound WHERE "idempotencyKey" = $1"#)
            .bind(format!("link:{code_id}"))
            .fetch_one(&pool)
            .await
            .expect("link confirmation");
    assert!(
        confirmation.contains("Linked. Messages here now reach \"Bot\"."),
        "confirmation: {confirmation}"
    );
    let spent: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM messaging_link_codes WHERE code = $1")
            .bind(&code)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(spent, 0, "code consumed");

    // Expired code: silence for a stranger, ordinary for linked.
    let owner = person(&pool, "linkexp", "shared").await;
    let expired_code = fresh_code('Z');
    seed_link_code(&pool, &owner, &expired_code, true).await;
    let mut ev = event(&owner, "h-exp", &expired_code);
    ev.from = format!("addr_exp_{}", uniq("n"));
    state.handle_direct(&ev).await.expect("expired stranger");
    let bound: i64 =
        sqlx::query_scalar(r#"SELECT COUNT(*) FROM messaging_identities WHERE address = $1"#)
            .bind(&ev.from)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(bound, 0);
    state
        .handle_direct(&event(&owner, "h-exp2", &expired_code))
        .await
        .expect("expired linked");
    assert_eq!(thread_messages(&pool, &owner.thread).await, 1);

    // Spent (no such row), another space's code, and a
    // linked sender re-pointing at their other bot.
    let owner = person(&pool, "linkswitch", "shared").await;
    let other_bot = format!("bot_switch_{}", uniq("b"));
    sqlx::query(
        r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "updatedAt")
           VALUES ($1,$2,$3,'Second','red','shared',now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&other_bot)
    .bind(&owner.space)
    .bind(&owner.user)
    .execute(&pool)
    .await
    .expect("second bot");
    sqlx::query(
        r#"INSERT INTO threads (id, "spaceId", "botId", "userId", "nextMessageSeq")
           VALUES ($1,$2,$3,$4,2) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(format!("thread_switch_{}", uniq("t")))
    .bind(&owner.space)
    .bind(&other_bot)
    .bind(&owner.user)
    .execute(&pool)
    .await
    .expect("second thread");
    let run = uniq("swcode");
    let code_id = format!("linkcode_{run}");
    let switch_code = fresh_code('Q');
    sqlx::query(
        r#"INSERT INTO messaging_link_codes (id, code, "userId", "spaceId", "botId", "expiresAt", "createdAt")
           VALUES ($1,$2,$3,$4,$5,now() + interval '5 minutes',now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&code_id)
    .bind(&switch_code)
    .bind(&owner.user)
    .bind(&owner.space)
    .bind(&other_bot)
    .execute(&pool)
    .await
    .expect("switch code");
    // Installation of another space: the code does not apply.
    let mut ev = event(&owner, "h-sw0", &switch_code);
    ev.installation_space_id = Some("space-elsewhere".to_owned());
    state.handle_direct(&ev).await.expect("other-space code");
    let bot_now: String =
        sqlx::query_scalar(r#"SELECT "botId" FROM messaging_identities WHERE id = $1"#)
            .bind(&owner.identity)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(bot_now, owner.bot, "other-space code must not repoint");
    // The same code from the linked sender repoints.
    state
        .handle_direct(&event(&owner, "h-sw1", &switch_code))
        .await
        .expect("switch code");
    let (bot_now, confirmation): (String, String) = sqlx::query_as(
        r#"SELECT i."botId",
                  (SELECT body FROM messaging_outbound WHERE "idempotencyKey" = $2)
           FROM messaging_identities i WHERE i.id = $1"#,
    )
    .bind(&owner.identity)
    .bind(format!("link:{code_id}"))
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(bot_now, other_bot);
    assert!(
        confirmation.contains("\"Second\""),
        "confirmation: {confirmation}"
    );
}

#[tokio::test]
#[ignore]
async fn leave_twice_leaves_each_newest() {
    let pool = connect().await;
    let (state, _) = state(&pool, false);
    let p = person(&pool, "leave", "shared").await;
    let mut memberships = Vec::new();
    for offset in [0_i64, 10] {
        let run = uniq("lchan");
        let channel = format!("channel_{run}");
        sqlx::query(
            r#"INSERT INTO messaging_channels (id, "threadId", provider, "createdAt", "updatedAt")
               VALUES ($1,$2,'telegram',now(),now()) ON CONFLICT (id) DO NOTHING"#,
        )
        .bind(&channel)
        .bind(format!("telegram:grp-{run}"))
        .execute(&pool)
        .await
        .expect("channel");
        let membership = format!("membership_{run}");
        sqlx::query(
            r#"INSERT INTO messaging_channel_members (id, "channelId", address, "identityId", status, "createdAt", "updatedAt")
               VALUES ($1,$2,$3,$4,'approved',now() + ($5 || ' seconds')::interval,now() + ($5 || ' seconds')::interval)
               ON CONFLICT (id) DO NOTHING"#,
        )
        .bind(&membership)
        .bind(&channel)
        .bind(&p.address)
        .bind(&p.identity)
        .bind(offset)
        .execute(&pool)
        .await
        .expect("membership");
        memberships.push(membership);
    }
    state
        .handle_direct(&event(&p, "h-leave1", "LEAVE"))
        .await
        .expect("leave 1");
    assert_eq!(membership_status(&pool, &memberships[1]).await, "left");
    assert_eq!(membership_status(&pool, &memberships[0]).await, "approved");
    let confirmation: String =
        sqlx::query_scalar(r#"SELECT body FROM messaging_outbound WHERE "idempotencyKey" = $1"#)
            .bind(format!("command:leave:{}", memberships[1]))
            .fetch_one(&pool)
            .await
            .expect("leave confirmation");
    assert_eq!(
        confirmation,
        "You've left the channel. Your agent will no longer post there. The group chat itself is unchanged."
    );
    state
        .handle_direct(&event(&p, "h-leave2", "LEAVE"))
        .await
        .expect("leave 2");
    assert_eq!(membership_status(&pool, &memberships[0]).await, "left");
    // A third LEAVE has nowhere to go: an ordinary message.
    state
        .handle_direct(&event(&p, "h-leave3", "LEAVE"))
        .await
        .expect("leave 3");
    assert_eq!(thread_messages(&pool, &p.thread).await, 1);
}

async fn stop_receipt(pool: &PgPool, p: &Person, handle: &str) -> Option<String> {
    sqlx::query_scalar(r#"SELECT body FROM messaging_outbound WHERE "idempotencyKey" = $1"#)
        .bind(format!("command:stop:{}:{handle}", p.identity))
        .fetch_optional(pool)
        .await
        .unwrap()
}

#[tokio::test]
#[ignore]
async fn stop_commands() {
    let pool = connect().await;
    let (state, _) = state(&pool, false);

    // Nothing running.
    let p = person(&pool, "stopnone", "shared").await;
    state
        .handle_direct(&event(&p, "h-stop0", "STOP"))
        .await
        .expect("stop empty");
    assert_eq!(
        stop_receipt(&pool, &p, "h-stop0").await.as_deref(),
        Some("Nothing is running.")
    );

    // A chat run stops, with the stopped note as the answer.
    let p = person(&pool, "stoprun", "shared").await;
    state
        .handle_direct(&event(&p, "h-before", "do work"))
        .await
        .expect("work message");
    let run_id: String = sqlx::query_scalar(
        r#"SELECT id FROM runs WHERE "threadId" = $1 ORDER BY "createdAt" DESC LIMIT 1"#,
    )
    .bind(&p.thread)
    .fetch_one(&pool)
    .await
    .unwrap();
    state
        .handle_direct(&event(&p, "h-stop1", "STOP"))
        .await
        .expect("stop");
    let status: String = sqlx::query_scalar("SELECT status FROM runs WHERE id = $1")
        .bind(&run_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(status, "cancelled");
    assert_eq!(
        stop_receipt(&pool, &p, "h-stop1").await.as_deref(),
        Some("Stopped. Anything already done stays done.")
    );

    // A background helper of the chat stops beside it.
    let p = person(&pool, "stophelp", "shared").await;
    state
        .handle_direct(&event(&p, "h-help0", "start helper work"))
        .await
        .expect("work message");
    let source_message: String = sqlx::query_scalar(
        r#"SELECT id FROM messages WHERE "threadId" = $1 ORDER BY seq DESC LIMIT 1"#,
    )
    .bind(&p.thread)
    .fetch_one(&pool)
    .await
    .unwrap();
    let helper_thread = format!("thread_helper_{}", uniq("h"));
    sqlx::query(
        r#"INSERT INTO threads (id, "spaceId", "memberBotId", "memberUserId", "userId", "nextMessageSeq")
           VALUES ($1,$2,$3,$4,$4,2) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&helper_thread)
    .bind(&p.space)
    .bind(&p.bot)
    .bind(&p.user)
    .execute(&pool)
    .await
    .expect("helper thread");
    let helper_task = format!("task_helper_{}", uniq("t"));
    sqlx::query(
        r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "createdAt", "updatedAt")
           VALUES ($1,$2,$3,$4,$5,'helper work','queued',now(),now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&helper_task)
    .bind(&p.space)
    .bind(&p.bot)
    .bind(&helper_thread)
    .bind(&p.user)
    .execute(&pool)
    .await
    .expect("helper task");
    let helper_run = format!("run_helper_{}", uniq("r"));
    sqlx::query(
        r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "userId", "taskId", status, trigger, "sourceMessageId", "createdAt", "updatedAt")
           VALUES ($1,$2,$3,$4,$5,$6,'queued','helper',$7,now(),now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&helper_run)
    .bind(&p.space)
    .bind(&p.bot)
    .bind(&helper_thread)
    .bind(&p.user)
    .bind(&helper_task)
    .bind(&source_message)
    .execute(&pool)
    .await
    .expect("helper run");
    state
        .handle_direct(&event(&p, "h-stop2", "STOP"))
        .await
        .expect("stop with helper");
    let status: String = sqlx::query_scalar("SELECT status FROM runs WHERE id = $1")
        .bind(&helper_run)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(status, "cancelled", "helper run stopped");

    // A routine's run beside the chat stops too (C2).
    let p = person(&pool, "stoproutine", "shared").await;
    let routine = format!("routine_{}", uniq("r"));
    sqlx::query(
        r#"INSERT INTO routines (id, "spaceId", "botId", "userId", name, prompt, crons, "inChat", active, "createdAt", "updatedAt")
           VALUES ($1,$2,$3,$4,'Watcher','watch',ARRAY[]::text[],false,true,now(),now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&routine)
    .bind(&p.space)
    .bind(&p.bot)
    .bind(&p.user)
    .execute(&pool)
    .await
    .expect("routine");
    let routine_task = format!("task_routine_{}", uniq("t"));
    sqlx::query(
        r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "createdAt", "updatedAt")
           VALUES ($1,$2,$3,$4,$5,'routine work','queued',now(),now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&routine_task)
    .bind(&p.space)
    .bind(&p.bot)
    .bind(&p.thread)
    .bind(&p.user)
    .execute(&pool)
    .await
    .expect("routine task");
    let routine_run = format!("run_routine_{}", uniq("r"));
    sqlx::query(
        r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "userId", "taskId", status, trigger, "routineId", "createdAt", "updatedAt")
           VALUES ($1,$2,$3,$4,$5,$6,'queued','routine',$7,now(),now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&routine_run)
    .bind(&p.space)
    .bind(&p.bot)
    .bind(&p.thread)
    .bind(&p.user)
    .bind(&routine_task)
    .bind(&routine)
    .execute(&pool)
    .await
    .expect("routine run");
    state
        .handle_direct(&event(&p, "h-stop3", "STOP"))
        .await
        .expect("stop with routine");
    let status: String = sqlx::query_scalar("SELECT status FROM runs WHERE id = $1")
        .bind(&routine_run)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(status, "cancelled", "routine run beside the chat stopped");

    // Two copies at once: one receipt row.
    let p = person(&pool, "stopdup", "shared").await;
    let ev_one = event(&p, "h-stopdup", "STOP");
    let ev_two = event(&p, "h-stopdup", "STOP");
    let first = state.handle_direct(&ev_one);
    let second = state.handle_direct(&ev_two);
    let (one, two) = tokio::join!(first, second);
    one.expect("stop copy one");
    two.expect("stop copy two");
    let receipts: i64 = sqlx::query_scalar(
        r#"SELECT COUNT(*) FROM messaging_outbound WHERE "idempotencyKey" = $1"#,
    )
    .bind(format!("command:stop:{}:h-stopdup", p.identity))
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(receipts, 1);
}

#[tokio::test]
#[ignore]
async fn same_message_twice_is_one_turn() {
    let pool = connect().await;
    let (state, _) = state(&pool, false);
    let p = person(&pool, "twice", "shared").await;
    let mut ev = event(&p, "h-twice", "hello once");
    ev.attachments = vec![MessagingInboundAttachment {
        name: "photo.jpg".to_owned(),
        mime_type: "image/jpeg".to_owned(),
        size: Some(12),
        reference: None,
    }];
    state.handle_direct(&ev).await.expect("first");
    // MSG-11: a file message settles in its sender turn
    // after the webhook; wait for it to land.
    let mut blocks = String::new();
    for _ in 0..200 {
        if let Ok(found) = sqlx::query_scalar::<_, String>(
            r#"SELECT blocks::text FROM messages WHERE "threadId" = $1"#,
        )
        .bind(&p.thread)
        .fetch_one(&pool)
        .await
        {
            blocks = found;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(!blocks.is_empty(), "first delivery landed");
    assert!(
        blocks.contains("[file: photo.jpg (unavailable: not received)]"),
        "D13 file line: {blocks}"
    );
    state.handle_direct(&ev).await.expect("second");
    assert_eq!(thread_messages(&pool, &p.thread).await, 1);
    let runs: i64 = sqlx::query_scalar(r#"SELECT COUNT(*) FROM runs WHERE "threadId" = $1"#)
        .bind(&p.thread)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(runs, 1);

    // At the same moment, concurrently.
    let p = person(&pool, "conc", "shared").await;
    let ev = event(&p, "h-conc", "hello together");
    let ev2 = ev.clone();
    let first = state.handle_direct(&ev2);
    let second = state.handle_direct(&ev);
    let (one, two) = tokio::join!(first, second);
    one.expect("concurrent one");
    two.expect("concurrent two");
    assert_eq!(thread_messages(&pool, &p.thread).await, 1);
    let runs: i64 = sqlx::query_scalar(r#"SELECT COUNT(*) FROM runs WHERE "threadId" = $1"#)
        .bind(&p.thread)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(runs, 1);
}

async fn seed_busy_run(pool: &PgPool, p: &Person, trigger: &str, status: &str) -> String {
    let source = format!("msg_seed_{}", uniq("s"));
    sqlx::query(
        r#"INSERT INTO messages (id, "threadId", role, blocks, "authorUserId", seq, "createdAt")
           VALUES ($1,$2,'user','[{"kind":"text","text":"earlier"}]'::jsonb,$3,1,now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&source)
    .bind(&p.thread)
    .bind(&p.user)
    .execute(pool)
    .await
    .expect("source message");
    let task = format!("task_busy_{}", uniq("t"));
    sqlx::query(
        r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "createdAt", "updatedAt")
           VALUES ($1,$2,$3,$4,$5,'earlier task','queued',now(),now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&task)
    .bind(&p.space)
    .bind(&p.bot)
    .bind(&p.thread)
    .bind(&p.user)
    .execute(pool)
    .await
    .expect("busy task");
    let run = format!("run_busy_{}", uniq("b"));
    sqlx::query(
        r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "userId", "taskId", status, trigger, "sourceMessageId", "leaseFence", "createdAt", "updatedAt")
           VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,7,now(),now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&run)
    .bind(&p.space)
    .bind(&p.bot)
    .bind(&p.thread)
    .bind(&p.user)
    .bind(&task)
    .bind(status)
    .bind(trigger)
    .bind(&source)
    .execute(pool)
    .await
    .expect("busy run");
    run
}

#[tokio::test]
#[ignore]
async fn busy_runs_join_or_hold() {
    let pool = connect().await;
    let (state, _) = state(&pool, false);

    // While a messaging run works, the next message joins it.
    let p = person(&pool, "busyjoin", "shared").await;
    let busy = seed_busy_run(&pool, &p, "messaging", "running").await;
    state
        .handle_direct(&event(&p, "h-join", "second"))
        .await
        .expect("join");
    let steering: Option<(String, Option<String>)> = sqlx::query_as(
        r#"SELECT "runId", "originTrigger" FROM steering_messages
           WHERE "messageId" IN (SELECT id FROM messages WHERE "threadId" = $1 AND "clientNonce" = 'messaging:telegram:h-join')"#,
    )
    .bind(&p.thread)
    .fetch_optional(&pool)
    .await
    .unwrap();
    assert_eq!(steering, Some((busy.clone(), Some("messaging".to_owned()))));
    let runs: i64 = sqlx::query_scalar(r#"SELECT COUNT(*) FROM runs WHERE "threadId" = $1"#)
        .bind(&p.thread)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(runs, 1, "no second run");

    // While an app run works, the message waits held.
    let p = person(&pool, "busyhold", "shared").await;
    let busy = seed_busy_run(&pool, &p, "user", "running").await;
    state
        .handle_direct(&event(&p, "h-hold", "second"))
        .await
        .expect("hold");
    let steering_run: Option<Option<String>> = sqlx::query_scalar(
        r#"SELECT "runId" FROM steering_messages
           WHERE "messageId" IN (SELECT id FROM messages WHERE "threadId" = $1 AND "clientNonce" = 'messaging:telegram:h-hold')"#,
    )
    .bind(&p.thread)
    .fetch_optional(&pool)
    .await
    .unwrap();
    assert_eq!(steering_run, Some(None), "held behind the app run");
    let message_run: String = sqlx::query_scalar(
        r#"SELECT "runId" FROM messages WHERE "threadId" = $1 AND "clientNonce" = 'messaging:telegram:h-hold'"#,
    )
    .bind(&p.thread)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(message_run, busy);
}

#[tokio::test]
#[ignore]
async fn takeover_wait_joins_and_wakes() {
    let pool = connect().await;
    let (state, _) = state(&pool, false);
    let p = person(&pool, "takeover", "shared").await;
    let busy = seed_busy_run(&pool, &p, "messaging", "waiting_takeover").await;
    state
        .handle_direct(&event(&p, "h-take", "while you hold the screen"))
        .await
        .expect("join takeover wait");
    let wake_at: Option<chrono::NaiveDateTime> =
        sqlx::query_scalar(r#"SELECT "wakeAt" FROM runs WHERE id = $1"#)
            .bind(&busy)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(wake_at.is_some(), "joining sets wakeAt (T8)");
    let steering_run: Option<String> = sqlx::query_scalar(
        r#"SELECT "runId" FROM steering_messages
           WHERE "messageId" IN (SELECT id FROM messages WHERE "threadId" = $1 AND "clientNonce" = 'messaging:telegram:h-take')"#,
    )
    .bind(&p.thread)
    .fetch_optional(&pool)
    .await
    .unwrap()
    .flatten();
    assert_eq!(steering_run.as_deref(), Some(busy.as_str()));
}

#[tokio::test]
#[ignore]
async fn old_message_never_regresses_inbound_marks() {
    let pool = connect().await;
    let (state, _) = state(&pool, false);
    let p = person(&pool, "oldmsg", "shared").await;
    let newer = Utc::now() - chrono::Duration::seconds(10);
    sqlx::query(
        r#"UPDATE messaging_identities
           SET "lastInboundAt" = $1, "dmThreadId" = 'telegram:previous',
               "outboundSinceInbound" = 5
           WHERE id = $2"#,
    )
    .bind(newer)
    .bind(&p.identity)
    .execute(&pool)
    .await
    .expect("identity marks");
    let mut ev = event(&p, "h-old", "delayed hello");
    ev.sent_at_secs = Some((Utc::now() - chrono::Duration::seconds(60)).timestamp());
    state.handle_direct(&ev).await.expect("old message");
    let (since, inbound_at, dm_thread) = identity_inbound(&pool, &p.identity).await;
    assert_eq!(since, 0, "any reply resets the streak (D4)");
    assert!(
        inbound_at.is_some_and(|at| (at - newer).num_milliseconds().abs() <= 1),
        "lastInboundAt never regresses (D5): {inbound_at:?} vs {newer:?}"
    );
    assert_eq!(dm_thread.as_deref(), Some("telegram:previous"));
    assert_eq!(thread_messages(&pool, &p.thread).await, 1);
}

#[tokio::test]
#[ignore]
async fn bot_switching_private_between_lookup_and_commit() {
    let pool = connect().await;
    let (state, _) = state(&pool, false);
    let p = person(&pool, "switch", "shared").await;
    seed_member(&pool, &p).await;
    // The mode switch lands between the chat lookup and
    // the claim: flip it inside the message insert (the
    // claim reads the bot row after the message exists).
    // The flip runs over dblink so it commits on its own
    // and survives the claim's rollback, as a real mode
    // switch racing the delivery would.
    let trigger_fn = format!("flip_mode_{}", uniq("f")).replace('-', "_");
    sqlx::query("CREATE EXTENSION IF NOT EXISTS dblink")
        .execute(&pool)
        .await
        .expect("dblink extension");
    let database_url = std::env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL");
    let conninfo = database_url
        .strip_prefix("postgres://")
        .unwrap_or(&database_url);
    let (credentials, location) = conninfo.split_once('@').expect("database url");
    let (user, password) = credentials.split_once(':').expect("database credentials");
    let (host_port, dbname) = location.split_once('/').expect("database location");
    let (host, port) = host_port.split_once(':').expect("database host");
    // The trigger runs inside the database container,
    // where the host-mapped port is the container's own.
    let port = if port == "55489" { "5432" } else { port };
    let flip_sql = format!(
        "UPDATE bots SET \"conversationMode\" = 'private' WHERE id = '{}'",
        p.bot.replace('\'', "''")
    );
    sqlx::query(sqlx::AssertSqlSafe(
        format!(
            r#"CREATE OR REPLACE FUNCTION {trigger_fn}() RETURNS trigger AS $fn$
           BEGIN
             PERFORM dblink_exec('host={host} port={port} dbname={dbname} user={user} password={password}', '{}');
             RETURN NEW;
           END $fn$ LANGUAGE plpgsql"#,
            flip_sql.replace('\'', "''")
        )
        .as_str(),
    ))
    .execute(&pool)
    .await
    .expect("flip function");
    sqlx::query(sqlx::AssertSqlSafe(
        format!(
            r#"CREATE TRIGGER {trigger_fn}_trg BEFORE INSERT ON messages
           FOR EACH ROW WHEN (NEW.role = 'user') EXECUTE FUNCTION {trigger_fn}()"#
        )
        .as_str(),
    ))
    .execute(&pool)
    .await
    .expect("flip trigger");
    let result = state
        .handle_direct(&event(&p, "h-switch", "after the switch"))
        .await;
    sqlx::query(sqlx::AssertSqlSafe(
        format!("DROP TRIGGER {trigger_fn}_trg ON messages").as_str(),
    ))
    .execute(&pool)
    .await
    .expect("drop trigger");
    sqlx::query(sqlx::AssertSqlSafe(
        format!("DROP FUNCTION {trigger_fn}()").as_str(),
    ))
    .execute(&pool)
    .await
    .expect("drop function");
    result.expect("delivered after one re-lookup (D10)");
    let member_thread: String = sqlx::query_scalar(
        r#"SELECT id FROM threads WHERE "memberBotId" = $1 AND "memberUserId" = $2"#,
    )
    .bind(&p.bot)
    .bind(&p.user)
    .fetch_one(&pool)
    .await
    .expect("member thread");
    assert_eq!(thread_messages(&pool, &member_thread).await, 1);
    assert_eq!(thread_messages(&pool, &p.thread).await, 0);
}

#[tokio::test]
#[ignore]
async fn deleting_space_drops_and_failure_retries() {
    let pool = connect().await;
    let (state, _) = state(&pool, false);

    // Space being deleted: dropped with success (D11).
    let p = person(&pool, "deleting", "shared").await;
    sqlx::query(r#"UPDATE spaces SET "deletingAt" = now() WHERE id = $1"#)
        .bind(&p.space)
        .execute(&pool)
        .await
        .expect("mark deleting");
    state
        .handle_direct(&event(&p, "h-del", "hello?"))
        .await
        .expect("deleting answered");
    assert_eq!(thread_messages(&pool, &p.thread).await, 0);

    // Storage failure (the identity's bot is gone): the
    // platform retries, nothing is written.
    let p = person(&pool, "gonebot", "shared").await;
    sqlx::query(r#"UPDATE messaging_identities SET "botId" = 'bot-gone' WHERE id = $1"#)
        .bind(&p.identity)
        .execute(&pool)
        .await
        .expect("dangle bot");
    let result = state.handle_direct(&event(&p, "h-gone", "hello?")).await;
    assert!(
        result.is_err(),
        "failure must reach the platform, got {result:?}"
    );
    assert_eq!(thread_messages(&pool, &p.thread).await, 0);
}

#[tokio::test]
#[ignore]
async fn stored_turn_is_sealed_and_run_rows_agree() {
    let pool = connect().await;
    let ring = ring();
    let (state, _) = state_with_ring(&pool, false, Some(ring.clone()));
    let p = person(&pool, "sealed", "shared").await;
    ring.mint_space_key(&format!("key_{}", uniq("k")), &p.space, 1);
    state
        .handle_direct(&event(&p, "h-sealed", "hello sealed world"))
        .await
        .expect("sealed deliver");
    let prompt: String = sqlx::query_scalar(
        r#"SELECT t.prompt FROM tasks t
           JOIN runs r ON r."taskId" = t.id
           WHERE r."threadId" = $1"#,
    )
    .bind(&p.thread)
    .fetch_one(&pool)
    .await
    .expect("task prompt");
    assert!(
        !prompt.contains("hello sealed world"),
        "prompt sealed: {prompt}"
    );
    let blocks: String =
        sqlx::query_scalar(r#"SELECT blocks::text FROM messages WHERE "threadId" = $1"#)
            .bind(&p.thread)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(
        !blocks.contains("hello sealed world"),
        "blocks sealed: {blocks}"
    );
    let payload: String = sqlx::query_scalar(
        r#"SELECT payload::text FROM events WHERE "threadId" = $1 AND type = 'thread.message.created'"#,
    )
    .bind(&p.thread)
    .fetch_one(&pool)
    .await
    .expect("event payload");
    assert!(
        !payload.contains("hello sealed world"),
        "event sealed: {payload}"
    );
    let (run_status, run_trigger): (String, String) =
        sqlx::query_as(r#"SELECT status, trigger FROM runs WHERE "threadId" = $1"#)
            .bind(&p.thread)
            .fetch_one(&pool)
            .await
            .unwrap();
    let (mirror_status, mirror_trigger): (String, String) =
        sqlx::query_as(r#"SELECT status, trigger FROM rakazo_runs WHERE thread_id = $1"#)
            .bind(&p.thread)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(run_status, mirror_status);
    assert_eq!(run_trigger, mirror_trigger);
    assert_eq!(run_trigger, "messaging");
}

#[tokio::test]
#[ignore]
async fn receipts_follow_the_answer() {
    let pool = connect().await;
    let (state, fake) = state(&pool, false);

    // Typing platform (teams descriptor): immediate.
    let p = person(&pool, "rcpttype", "shared").await;
    sqlx::query(r#"UPDATE messaging_identities SET provider = 'teams' WHERE id = $1"#)
        .bind(&p.identity)
        .execute(&pool)
        .await
        .expect("teams identity");
    let mut ev = event(&p, "h-typing", "hi there");
    ev.provider = "teams".to_owned();
    ev.thread_id = "teams:conv-1".to_owned();
    state.handle_direct(&ev).await.expect("typing deliver");
    tokio::time::sleep(Duration::from_millis(30)).await;
    {
        let calls = fake.calls.lock().unwrap();
        assert_eq!(calls.len(), 1, "typing sent at once: {calls:?}");
        assert_eq!(calls[0].2, Receipt::Typing);
    }

    // Reaction platform, unanswered: sent after the delay.
    let p = person(&pool, "rcptlate", "shared").await;
    sqlx::query(r#"UPDATE messaging_identities SET provider = 'slack' WHERE id = $1"#)
        .bind(&p.identity)
        .execute(&pool)
        .await
        .expect("slack identity");
    let mut ev = event(&p, "1700000000.000200", "hi there");
    ev.provider = "slack".to_owned();
    ev.thread_id = "slack:D1".to_owned();
    state.handle_direct(&ev).await.expect("slack deliver");
    tokio::time::sleep(Duration::from_millis(160)).await;
    {
        let calls = fake.calls.lock().unwrap();
        assert!(
            calls
                .iter()
                .any(|c| c.2 == Receipt::Reaction && c.1 == "1700000000.000200"),
            "late reaction sent: {calls:?}"
        );
    }

    // Reaction platform, answered inside the window: silent.
    let p = person(&pool, "rcptearly", "shared").await;
    sqlx::query(r#"UPDATE messaging_identities SET provider = 'slack' WHERE id = $1"#)
        .bind(&p.identity)
        .execute(&pool)
        .await
        .expect("slack identity");
    let mut ev = event(&p, "1700000000.000300", "hi there");
    ev.provider = "slack".to_owned();
    ev.thread_id = "slack:D2".to_owned();
    state.handle_direct(&ev).await.expect("slack deliver 2");
    let run_id: String = sqlx::query_scalar(
        r#"SELECT id FROM runs WHERE "threadId" = $1 ORDER BY "createdAt" DESC LIMIT 1"#,
    )
    .bind(&p.thread)
    .fetch_one(&pool)
    .await
    .unwrap();
    sqlx::query(r#"UPDATE runs SET status = 'failed' WHERE id = $1"#)
        .bind(&run_id)
        .execute(&pool)
        .await
        .expect("fail the run");
    tokio::time::sleep(Duration::from_millis(160)).await;
    let calls = fake.calls.lock().unwrap();
    assert!(
        !calls.iter().any(|c| c.1 == "1700000000.000300"),
        "answered run gets no reaction: {calls:?}"
    );
}

#[tokio::test]
#[ignore]
async fn open_signup_provisions_first_contact() {
    let pool = connect().await;
    let (state, _) = state(&pool, true);
    let tag = uniq("signup");
    let mut ev = event(
        &Person {
            space: "x".into(),
            user: "x".into(),
            bot: "x".into(),
            thread: "x".into(),
            identity: "x".into(),
            address: format!("addr_{tag}"),
        },
        "h-signup",
        "hello new world",
    );
    ev.from_label = Some("New Person".to_owned());
    state.handle_direct(&ev).await.expect("signup deliver");
    let identity: Option<(String, String, String)> = sqlx::query_as(
        r#"SELECT "userId", "spaceId", "botId" FROM messaging_identities WHERE address = $1"#,
    )
    .bind(&ev.from)
    .fetch_optional(&pool)
    .await
    .unwrap();
    let (user_id, space_id, bot_id) = identity.expect("identity provisioned");
    assert!(user_id.ends_with("-msg"), "synthetic user: {user_id}");
    let bot_name: String = sqlx::query_scalar("SELECT name FROM bots WHERE id = $1")
        .bind(&bot_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(bot_name, "Assistant");
    let messages: i64 = sqlx::query_scalar(
        r#"SELECT COUNT(*) FROM messages m
           JOIN threads t ON t.id = m."threadId" WHERE t."botId" = $1"#,
    )
    .bind(&bot_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(messages, 1, "first message delivered after provisioning");
    let _ = space_id;
    // The same sender writing again reuses the provision.
    state
        .handle_direct(&event(
            &Person {
                space: "x".into(),
                user: "x".into(),
                bot: "x".into(),
                thread: "x".into(),
                identity: "x".into(),
                address: ev.from.clone(),
            },
            "h-signup2",
            "again",
        ))
        .await
        .expect("second message");
    let identities: i64 =
        sqlx::query_scalar(r#"SELECT COUNT(*) FROM messaging_identities WHERE address = $1"#)
            .bind(&ev.from)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(identities, 1);
}

async fn seed_routine(pool: &PgPool, p: &Person, id: &str) {
    sqlx::query(
        r#"INSERT INTO routines (id, "spaceId", "botId", "userId", name, prompt, crons, timezone,
             active, "messageProvider", "eventFilters", "updatedAt")
           VALUES ($1,$2,$3,$4,'Watch direct','routine work',ARRAY[]::text[],'UTC',true,'telegram','{}'::jsonb,now())"#,
    )
    .bind(id)
    .bind(&p.space)
    .bind(&p.bot)
    .bind(&p.user)
    .execute(pool)
    .await
    .expect("seed routine");
}

async fn thread_runs(pool: &PgPool, thread: &str, trigger: &str) -> i64 {
    sqlx::query_scalar::<_, i64>(
        r#"SELECT COUNT(*) FROM runs WHERE "threadId" = $1 AND trigger = $2"#,
    )
    .bind(thread)
    .bind(trigger)
    .fetch_one(pool)
    .await
    .expect("run count")
}

// MSG-12 W10: a message routine owns the direct delivery;
// a STOP-quieted message starts nothing.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn direct_routine_beats_ordinary_turn_and_stop_quiet_skips_it() {
    let pool = connect().await;
    let (state, _receipts) = state(&pool, false);
    let p = person(&pool, "droutine", "shared").await;
    seed_routine(&pool, &p, &format!("routine_{}", uniq("dr"))).await;
    state
        .handle_direct(&event(&p, "h-dr1", "summarize this"))
        .await
        .expect("direct");
    assert_eq!(
        thread_runs(&pool, &p.thread, "webhook").await,
        1,
        "the routine started its run"
    );
    assert_eq!(
        thread_runs(&pool, &p.thread, "messaging").await,
        0,
        "no ordinary turn once the routine starts"
    );
    let prompt: String = sqlx::query_scalar(
        r#"SELECT t.prompt FROM runs r JOIN tasks t ON t.id = r."taskId"
           WHERE r."threadId" = $1 AND r.trigger = 'webhook'"#,
    )
    .bind(&p.thread)
    .fetch_one(&pool)
    .await
    .expect("routine prompt");
    assert!(prompt.contains("routine work"), "routine block aboard");
    assert!(
        prompt.contains("[Messaging Event: telegram]"),
        "fence label"
    );
    assert!(prompt.contains("\"direct\""), "direct kind in payload");

    // Quieted on the settle path (an attachment message
    // whose stop landed after it was recorded): neither the
    // routine nor an ordinary run starts (W10). The stop
    // row is future-dated so the check is race-free.
    let p2 = person(&pool, "droutineq", "shared").await;
    seed_routine(&pool, &p2, &format!("routine_{}", uniq("drq"))).await;
    sqlx::query(
        r#"INSERT INTO messaging_outbound
             (id, "idempotencyKey", kind, "identityId", body, status, "providerHandle", "createdAt", "updatedAt")
           VALUES ($1,$2,'dm',$3,'Stopped.','sent','ph-drq',now() + interval '1 hour',now())"#,
    )
    .bind(format!("out_{}", uniq("drq")))
    .bind(format!("command:stop:{}:h-drq0", p2.identity))
    .bind(&p2.identity)
    .execute(&pool)
    .await
    .expect("seed stop row");
    let mut quieted = event(&p2, "h-drq1", "summarize this");
    quieted.attachments = vec![MessagingInboundAttachment {
        name: "note.txt".to_owned(),
        mime_type: "text/plain".to_owned(),
        size: Some(4),
        reference: Some("https://files.example.invalid/note.txt".to_owned()),
    }];
    state.handle_direct(&quieted).await.expect("quieted direct");
    // The settle runs behind the downloads; wait until the
    // quieted message has joined the chat before counting.
    for _ in 0..40 {
        if thread_messages(&pool, &p2.thread).await > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        thread_runs(&pool, &p2.thread, "webhook").await,
        0,
        "a quieted message starts no routine"
    );
    assert_eq!(
        thread_runs(&pool, &p2.thread, "messaging").await,
        0,
        "a quieted message starts no ordinary run either"
    );
}
