//! MSG-18 acceptance: the Postgres-backed `mail.*`
//! procedures over the bot mailbox tables.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use rakazo_api::auth_guard::ActorContext;
use rakazo_api::mail_pg::{PgMailStore, router_with_store};
use rakazo_auth::content_crypto::{ContentLocation, seal_text, search_tokens};
use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_contracts::ids::Actor;
use rakazo_db::PgJobQueue;
use rakazo_db::bot_mail::{BotMailRepository, new_row_id};
use serde_json::{Value, json};
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use tower::ServiceExt;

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

struct Fx {
    space: String,
    owner: String,
    other: String,
    bot: String,
    bot_no_addr: String,
}

async fn setup(pool: &PgPool, tag: &str, with_address: bool) -> Fx {
    let run = uniq(tag);
    let space = format!("space_{run}");
    let owner = format!("user_owner_{run}");
    let other = format!("user_other_{run}");
    let bot = format!("bot_{run}");
    let bot_no_addr = format!("botna_{run}");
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
    }
    for (bot_id, name) in [(&bot, "Mailbot"), (&bot_no_addr, "Quiet")] {
        sqlx::query(
            r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "updatedAt")
               VALUES ($1,$2,$3,$4,'blue','shared',now()) ON CONFLICT (id) DO NOTHING"#,
        )
        .bind(bot_id)
        .bind(&space)
        .bind(&owner)
        .bind(name)
        .execute(pool)
        .await
        .expect("bot");
    }
    sqlx::query(
        r#"UPDATE "user" SET "emailVerified" = TRUE, "botEmailRepliesEnabled" = TRUE,
           "botEmailAllowedRecipients" = ARRAY['Person@example.com','ann@sender.test','bee@sender.test','eve@sender.test','a@b.test']
           WHERE id = $1"#,
    )
    .bind(&owner)
    .execute(pool)
    .await
    .expect("sender rights");
    if with_address {
        sqlx::query(
            r#"INSERT INTO bot_email_addresses (name, "botId") VALUES ($1,$2)
               ON CONFLICT (name) DO NOTHING"#,
        )
        .bind(format!("mailbot-{run}"))
        .bind(&bot)
        .execute(pool)
        .await
        .expect("address");
    }
    Fx {
        space,
        owner,
        other,
        bot,
        bot_no_addr,
    }
}

/// Seeds one plaintext incoming message row.
#[allow(clippy::too_many_arguments)]
async fn add_message(
    pool: &PgPool,
    fx: &Fx,
    id: &str,
    thread_id: Option<&str>,
    subject: &str,
    text: &str,
    from_address: &str,
    from_name: &str,
    sent: bool,
    read: bool,
    archived: bool,
    age_secs: i64,
) {
    sqlx::query(
        r#"INSERT INTO bot_email_messages
             (id, "spaceId", "botId", key, "messageId", "threadId", "references",
              "fromAddress", "fromName", verified, sent, "readAt", subject, text,
              "searchTokens", "archivedAt", "receivedAt")
           VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,TRUE,$10,
                   CASE WHEN $11 THEN now() - make_interval(secs => $13) END,
                   $14,$15,NULL,
                   CASE WHEN $12 THEN now() - make_interval(secs => $13) END,
                   now() - make_interval(secs => $13))
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(id)
    .bind(&fx.space)
    .bind(&fx.bot)
    .bind(format!("key:{id}"))
    .bind(format!("<{id}@sender.test>"))
    .bind(thread_id)
    .bind(Vec::<String>::new())
    .bind(from_address)
    .bind(from_name)
    .bind(sent)
    .bind(read)
    .bind(archived)
    .bind(age_secs as f64)
    .bind(subject)
    .bind(text)
    .execute(pool)
    .await
    .expect("message row");
}

fn actor_ctx(fx: &Fx, user: &str, labs: &[&str]) -> ActorContext {
    ActorContext {
        actor: Actor {
            user_id: rakazo_contracts::ids::Id::new(user.to_owned()).unwrap(),
            space_id: rakazo_contracts::ids::Id::new(fx.space.clone()).unwrap(),
            email: format!("{user}@example.test"),
            is_deployment_owner: false,
        },
        session_id: Some("session_1".into()),
        space_paused: Some(false),
        user_labs: labs.iter().map(|lab| lab.to_string()).collect(),
        browser_session_cookie: None,
        native_session_id: None,
    }
}

fn plain_store(pool: &PgPool) -> Arc<PgMailStore> {
    Arc::new(
        PgMailStore::with_parts(
            BotMailRepository::new(pool.clone()),
            Vec::new(),
            Some("mail.test".to_owned()),
        )
        .with_email_provider(Some(std::sync::Arc::new(
            rakazo_adapters::mailer::EmulatorEmail::new(),
        )))
        .with_deployment_labs(Vec::new()),
    )
}

async fn post(
    store: &Arc<PgMailStore>,
    actor: ActorContext,
    path: &str,
    input: Value,
) -> (StatusCode, Value) {
    let app = router_with_store(Arc::clone(store), None).layer(axum::Extension(actor));
    let request = Request::builder()
        .method("POST")
        .uri(path)
        .header("content-type", "application/json")
        .body(Body::from(json!({ "json": input }).to_string()))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

fn data(value: &Value) -> &Value {
    value.get("json").unwrap_or(value)
}

async fn search_threads(
    store: &Arc<PgMailStore>,
    actor: ActorContext,
    query: &str,
) -> (StatusCode, Value) {
    post(
        store,
        actor,
        "/rpc/mail/threads",
        json!({ "folder": "inbox", "search": query }),
    )
    .await
}

/// Acceptance 1 (C1/L1): the mail lab gates every
/// procedure — off, on for the person, on for the
/// deployment.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn lab_gate() {
    let pool = connect().await;
    let fx = setup(&pool, "lab", true).await;
    let store = plain_store(&pool);
    // Off.
    let (status, body) = post(
        &store,
        actor_ctx(&fx, &fx.owner, &[]),
        "/rpc/mail/mailboxes",
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["code"], "FORBIDDEN");
    assert_eq!(body["message"], "Mail is not enabled for this account");
    // On for the person.
    let (status, body) = post(
        &store,
        actor_ctx(&fx, &fx.owner, &["mail"]),
        "/rpc/mail/mailboxes",
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // On for the deployment (injected labs, empty user labs).
    let store = Arc::new(
        PgMailStore::with_parts(
            BotMailRepository::new(pool.clone()),
            vec!["mail".to_owned()],
            Some("mail.test".to_owned()),
        )
        .with_deployment_labs(vec!["mail".to_owned()]),
    );
    let (status, body) = post(
        &store,
        actor_ctx(&fx, &fx.owner, &[]),
        "/rpc/mail/mailboxes",
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // Another person's labs do not open the owner's boxes.
    let (status, body) = post(
        &store,
        actor_ctx(&fx, &fx.other, &["mail"]),
        "/rpc/mail/mailboxes",
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        data(&body).as_array().is_some_and(|rows| rows.is_empty()),
        "other owns no mailbox: {body}"
    );
}

/// Acceptance 2/3 (C2-C5): mailbox rows and folder
/// summaries with the TS shapes — first subject,
/// latest snippet, participants, unread counts.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn mailbox_and_folder_shapes() {
    let pool = connect().await;
    let fx = setup(&pool, "shape", true).await;
    let store = plain_store(&pool);
    let actor = actor_ctx(&fx, &fx.owner, &["mail"]);
    // One standalone unread message (null threadId).
    add_message(
        &pool,
        &fx,
        &uniq("m1_"),
        None,
        "Quarterly report",
        "Body one\nwith\tlines  here",
        "ann@sender.test",
        "Ann",
        false,
        false,
        false,
        300,
    )
    .await;
    // A two-message thread: first answers, then a reply.
    let thread = uniq("thr");
    add_message(
        &pool,
        &fx,
        &uniq("m2_"),
        Some(&thread),
        "Question about the launch",
        "First body",
        "bee@sender.test",
        "Bee",
        false,
        true,
        false,
        200,
    )
    .await;
    add_message(
        &pool,
        &fx,
        &uniq("m3_"),
        Some(&thread),
        "",
        "Reply  body\n\nsecond",
        "mailbot@x.test",
        "Mailbot",
        true,
        true,
        false,
        100,
    )
    .await;
    let (status, body) = post(&store, actor.clone(), "/rpc/mail/mailboxes", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let boxes = data(&body).as_array().expect("mailboxes");
    assert_eq!(boxes.len(), 1, "{body}");
    assert_eq!(boxes[0]["provider"], "bot");
    assert!(
        boxes[0]["address"]
            .as_str()
            .is_some_and(|a| a.ends_with("@mail.test")),
        "{body}"
    );
    assert_eq!(boxes[0]["displayName"], "Mailbot");
    assert_eq!(boxes[0]["unreadCount"], 1);
    // Inbox: both threads, newest thread first.
    let (status, body) = post(
        &store,
        actor.clone(),
        "/rpc/mail/threads",
        json!({ "folder": "inbox" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let threads = data(&body)["threads"].as_array().expect("threads");
    assert_eq!(threads.len(), 2, "{body}");
    assert_eq!(threads[0]["id"], thread);
    assert_eq!(threads[0]["subject"], "Question about the launch");
    assert_eq!(threads[0]["snippet"], "Reply body second");
    assert_eq!(threads[0]["messageCount"], 2);
    assert_eq!(threads[0]["hasSent"], true);
    assert_eq!(threads[0]["unread"], false);
    assert_eq!(threads[0]["participants"], json!(["Bee", "Mailbot"]));
    assert_eq!(threads[1]["unread"], true);
    assert_eq!(threads[1]["snippet"], "Body one with lines here");
    // Unread folder: only the standalone.
    let (status, body) = post(
        &store,
        actor.clone(),
        "/rpc/mail/threads",
        json!({ "folder": "unread" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        data(&body)["threads"].as_array().unwrap().len(),
        1,
        "{body}"
    );
    // Sent folder: the answered thread.
    let (status, body) = post(
        &store,
        actor.clone(),
        "/rpc/mail/threads",
        json!({ "folder": "sent" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let sent = data(&body)["threads"].as_array().unwrap();
    assert_eq!(sent.len(), 1, "{body}");
    assert_eq!(sent[0]["id"], thread);
    // Archived folder: empty.
    let (status, body) = post(
        &store,
        actor.clone(),
        "/rpc/mail/threads",
        json!({ "folder": "archived" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        data(&body)["threads"].as_array().unwrap().len(),
        0,
        "{body}"
    );
    // limit validation.
    let (status, body) = post(
        &store,
        actor.clone(),
        "/rpc/mail/threads",
        json!({ "folder": "inbox", "limit": 101 }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    // Thread detail: oldest first, labels present.
    let label_id = uniq("label");
    sqlx::query(
        r#"INSERT INTO email_labels (id, "spaceId", "botId", name, color)
           VALUES ($1,$2,$3,'Urgent','red')"#,
    )
    .bind(&label_id)
    .bind(&fx.space)
    .bind(&fx.bot)
    .execute(&pool)
    .await
    .expect("label");
    sqlx::query(
        r#"INSERT INTO bot_email_message_labels ("messageId", "labelId")
           SELECT id, $2 FROM bot_email_messages WHERE "botId" = $1 AND "threadId" = $3 LIMIT 1"#,
    )
    .bind(&fx.bot)
    .bind(&label_id)
    .bind(&thread)
    .execute(&pool)
    .await
    .expect("link");
    let (status, body) = post(
        &store,
        actor.clone(),
        "/rpc/mail/thread",
        json!({ "mailboxId": fx.bot, "threadId": thread }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let detail = data(&body);
    assert_eq!(detail["subject"], "Question about the launch");
    assert_eq!(detail["messages"].as_array().unwrap().len(), 2);
    assert_eq!(detail["labels"][0]["name"], "Urgent");
    assert_eq!(detail["messages"][0]["labelIds"], json!([label_id]));
    // Unknown thread and foreign mailbox.
    let (status, body) = post(
        &store,
        actor.clone(),
        "/rpc/mail/thread",
        json!({ "mailboxId": fx.bot, "threadId": "no-such-thread" }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["message"], "Thread not found");
    let (status, body) = post(
        &store,
        actor_ctx(&fx, &fx.other, &["mail"]),
        "/rpc/mail/thread",
        json!({ "mailboxId": fx.bot, "threadId": thread }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["message"], "Mailbox not found");
    let _ = actor;
}

/// Acceptance 3 (C6): the `through` boundary limits
/// thread-state writes; a missing boundary refuses.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn thread_state_through_boundary() {
    let pool = connect().await;
    let fx = setup(&pool, "state", true).await;
    let store = plain_store(&pool);
    let actor = actor_ctx(&fx, &fx.owner, &["mail"]);
    let thread = uniq("thr");
    let first = uniq("m1_");
    let second = uniq("m2_");
    let third = uniq("m3_");
    add_message(
        &pool,
        &fx,
        &first,
        Some(&thread),
        "S",
        "one",
        "a@b.test",
        "A",
        false,
        false,
        false,
        300,
    )
    .await;
    add_message(
        &pool,
        &fx,
        &second,
        Some(&thread),
        "S",
        "two",
        "a@b.test",
        "A",
        false,
        false,
        false,
        200,
    )
    .await;
    add_message(
        &pool,
        &fx,
        &third,
        Some(&thread),
        "S",
        "three",
        "a@b.test",
        "A",
        false,
        false,
        false,
        100,
    )
    .await;
    // Read through the second: first two read, third not.
    let (status, body) = post(
        &store,
        actor.clone(),
        "/rpc/mail/setThreadState",
        json!({ "mailboxId": fx.bot, "threadId": thread, "read": true, "throughMessageId": second }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(data(&body)["updated"], 2, "{body}");
    let read_flags: Vec<Option<bool>> = sqlx::query_scalar(
        r#"SELECT "readAt" IS NOT NULL FROM bot_email_messages WHERE "threadId" = $1 ORDER BY "receivedAt" ASC"#,
    )
    .bind(&thread)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(read_flags, vec![Some(true), Some(true), Some(false)]);
    // Archive through the first only.
    let (status, body) = post(
        &store,
        actor.clone(),
        "/rpc/mail/setThreadState",
        json!({ "mailboxId": fx.bot, "threadId": thread, "archived": true, "throughMessageId": first }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(data(&body)["updated"], 1, "{body}");
    let archived_flags: Vec<Option<bool>> = sqlx::query_scalar(
        r#"SELECT "archivedAt" IS NOT NULL FROM bot_email_messages WHERE "threadId" = $1 ORDER BY "receivedAt" ASC"#,
    )
    .bind(&thread)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(archived_flags, vec![Some(true), Some(false), Some(false)]);
    // Missing boundary message.
    let (status, body) = post(
        &store,
        actor.clone(),
        "/rpc/mail/setThreadState",
        json!({ "mailboxId": fx.bot, "threadId": thread, "read": true, "throughMessageId": "ghost" }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["message"], "Message not found in thread");
    // Neither flag: refused.
    let (status, body) = post(
        &store,
        actor,
        "/rpc/mail/setThreadState",
        json!({ "mailboxId": fx.bot, "threadId": thread }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

/// Acceptance 5 (C8, plaintext side): literal search
/// is escaped and case-insensitive over the four fields.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn search_plaintext_literal() {
    let pool = connect().await;
    let fx = setup(&pool, "search", true).await;
    let store = plain_store(&pool);
    let actor = actor_ctx(&fx, &fx.owner, &["mail"]);
    add_message(
        &pool,
        &fx,
        &uniq("s1_"),
        None,
        "Invoice 100% due",
        "pay up",
        "billing@x.test",
        "Billing",
        false,
        true,
        false,
        300,
    )
    .await;
    add_message(
        &pool,
        &fx,
        &uniq("s2_"),
        None,
        "Stocktake",
        "we counted 1000 items",
        "ops@x.test",
        "Ops",
        false,
        true,
        false,
        200,
    )
    .await;
    add_message(
        &pool,
        &fx,
        &uniq("s3_"),
        None,
        "Notes",
        "contains NEEDLEWORD here",
        "ops@x.test",
        "Ops",
        false,
        true,
        false,
        100,
    )
    .await;
    // "100%" matches only the literal invoice (escaped).
    let (status, body) = search_threads(&store, actor.clone(), "100%").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let threads = data(&body)["threads"].as_array().unwrap();
    assert_eq!(threads.len(), 1, "{body}");
    assert_eq!(threads[0]["subject"], "Invoice 100% due");
    // Case-insensitive body match.
    let (status, body) = search_threads(&store, actor.clone(), "needleword").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let threads = data(&body)["threads"].as_array().unwrap();
    assert_eq!(threads.len(), 1, "{body}");
    // No match at all.
    let (status, body) = search_threads(&store, actor.clone(), "absent phrase").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        data(&body)["threads"].as_array().unwrap().len(),
        0,
        "{body}"
    );
    let _ = actor;
}

fn sealed_ring() -> Arc<ContentKeyRing> {
    unsafe { std::env::set_var("ENCRYPTION_KEY", "cd".repeat(32)) };
    Arc::new(ContentKeyRing::from_process_env().expect("ring"))
}

fn sealed_store(pool: &PgPool, ring: Arc<ContentKeyRing>) -> Arc<PgMailStore> {
    Arc::new(
        PgMailStore::with_parts(
            BotMailRepository::with_keyring(pool.clone(), Some(ring)),
            Vec::new(),
            Some("mail.test".to_owned()),
        )
        .with_email_provider(Some(std::sync::Arc::new(
            rakazo_adapters::mailer::EmulatorEmail::new(),
        ))),
    )
}

/// Seeds one sealed incoming row under `key_space`'s
/// current key, with its search tokens.
#[allow(clippy::too_many_arguments)]
async fn add_sealed(
    pool: &PgPool,
    fx: &Fx,
    ring: &ContentKeyRing,
    key_space: &str,
    id: &str,
    subject: &str,
    text: &str,
    from_address: &str,
    from_name: &str,
) {
    let key = rakazo_db::space_keys::ensure_current_key(pool, ring, key_space)
        .await
        .expect("key")
        .expect("current key");
    let loc = |column: &str| ContentLocation {
        table: "bot_email_messages".to_owned(),
        column: column.to_owned(),
        row_id: id.to_owned(),
        owner: fx.bot.clone(),
    };
    let fields = [
        from_address.to_owned(),
        from_name.to_owned(),
        subject.to_owned(),
        text.to_owned(),
    ];
    let tokens = search_tokens(&key, &fields.join("\n"), &fields, false);
    sqlx::query(
        r#"INSERT INTO bot_email_messages
             (id, "spaceId", "botId", key, "messageId", "fromAddress", "fromName",
              verified, sent, "readAt", subject, text, "searchTokens", "receivedAt")
           VALUES ($1,$2,$3,$4,$5,$6,$7,TRUE,FALSE,now(),$8,$9,$10,now() - interval '10 minutes')"#,
    )
    .bind(id)
    .bind(&fx.space)
    .bind(&fx.bot)
    .bind(format!("key:{id}"))
    .bind(format!("<{id}@sender.test>"))
    .bind(seal_text(&key, &loc("fromAddress"), from_address))
    .bind(seal_text(&key, &loc("fromName"), from_name))
    .bind(seal_text(&key, &loc("subject"), subject))
    .bind(seal_text(&key, &loc("text"), text))
    .bind(tokens)
    .execute(pool)
    .await
    .expect("sealed row");
}

/// Acceptance 5 (C8, sealed side): token search finds
/// the sealed row; a row sealed under another space's
/// key is not found by token or plaintext.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn search_sealed_tokens() {
    let pool = connect().await;
    let fx = setup(&pool, "sealedsearch", true).await;
    let ring = sealed_ring();
    let store = sealed_store(&pool, Arc::clone(&ring));
    let actor = actor_ctx(&fx, &fx.owner, &["mail"]);
    add_sealed(
        &pool,
        &fx,
        &ring,
        &fx.space,
        &uniq("sec_"),
        "Sealed quarterly report",
        "the sealedonlyword lives here",
        "ann@sender.test",
        "Ann",
    )
    .await;
    // A plaintext row in the same mailbox.
    add_message(
        &pool,
        &fx,
        &uniq("pl_"),
        None,
        "quarterly draft",
        "plain body",
        "bee@sender.test",
        "Bee",
        false,
        true,
        false,
        400,
    )
    .await;
    // A row sealed under another space's key, with a
    // unique word.
    let other_space = uniq("otherspace");
    add_sealed(
        &pool,
        &fx,
        &ring,
        &other_space,
        &uniq("sec2_"),
        "Foreign memo",
        "foreignonlyword lives here",
        "eve@sender.test",
        "Eve",
    )
    .await;
    // Token search finds the sealed row by its subject word.
    let (status, body) = search_threads(&store, actor.clone(), "quarterly").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let subjects: Vec<&str> = data(&body)["threads"]
        .as_array()
        .expect("threads")
        .iter()
        .filter_map(|t| t["subject"].as_str())
        .collect();
    assert!(subjects.contains(&"Sealed quarterly report"), "{body}");
    assert!(subjects.contains(&"quarterly draft"), "{body}");
    // A word only inside the sealed text, found via tokens.
    let (status, body) = search_threads(&store, actor.clone(), "sealedonlyword").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let threads = data(&body)["threads"].as_array().unwrap();
    assert_eq!(threads.len(), 1, "{body}");
    assert_eq!(threads[0]["subject"], "Sealed quarterly report");
    // The foreign-key row never matches.
    let (status, body) = search_threads(&store, actor.clone(), "foreignonlyword").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        data(&body)["threads"].as_array().unwrap().len(),
        0,
        "{body}"
    );
}

/// Acceptance 4/6 (C9, C10): send records the row,
/// replies thread and reference correctly, and the
/// refusal texts are TS's.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn send_records_and_replies() {
    let pool = connect().await;
    let fx = setup(&pool, "send", true).await;
    let store = plain_store(&pool);
    let actor = actor_ctx(&fx, &fx.owner, &["mail"]);
    // A new send: recipient domain lowercased, row read.
    let (status, body) = post(
        &store,
        actor.clone(),
        "/rpc/mail/send",
        json!({ "mailboxId": fx.bot, "to": ["Person@Example.COM"], "subject": "Hello there", "text": "first mail" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let sent = data(&body).clone();
    assert_eq!(sent["to"], json!(["Person@example.com"]));
    assert!(
        sent["from"]
            .as_str()
            .is_some_and(|f| f.ends_with("@mail.test")),
        "{sent}"
    );
    let row: Option<(bool, bool)> = sqlx::query_as(
        r#"SELECT sent, "readAt" IS NOT NULL FROM bot_email_messages WHERE id = $1"#,
    )
    .bind(sent["id"].as_str().unwrap())
    .fetch_optional(&pool)
    .await
    .expect("row");
    assert_eq!(row, Some((true, true)));
    // An incoming message to reply to (null thread).
    let incoming = uniq("in_");
    add_message(
        &pool,
        &fx,
        &incoming,
        None,
        "Launch question",
        "when?",
        "ann@sender.test",
        "Ann",
        false,
        true,
        false,
        60,
    )
    .await;
    let (status, body) = post(
        &store,
        actor.clone(),
        "/rpc/mail/send",
        json!({ "mailboxId": fx.bot, "to": ["ann@sender.test"], "text": "at noon", "inReplyToMessageId": incoming }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let reply = data(&body).clone();
    assert_eq!(reply["threadId"], incoming, "{reply}");
    let stored: Option<(String, Vec<String>, Option<String>)> = sqlx::query_as(
        r#"SELECT subject, "references", "threadId" FROM bot_email_messages WHERE id = $1"#,
    )
    .bind(reply["id"].as_str().unwrap())
    .fetch_optional(&pool)
    .await
    .expect("reply row");
    let (subject, references, thread_id) = stored.expect("stored");
    assert_eq!(subject, "Re: Launch question");
    assert_eq!(references, vec![format!("<{incoming}@sender.test>")]);
    assert_eq!(thread_id.as_deref(), Some(incoming.as_str()));
    // A reply whose subject already starts Re: keeps it.
    let (status, body) = post(
        &store,
        actor.clone(),
        "/rpc/mail/send",
        json!({ "mailboxId": fx.bot, "to": ["ann@sender.test"], "subject": "Re: Launch question", "text": "again", "inReplyToMessageId": reply["id"].as_str().unwrap() }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let stored_subject: Option<String> =
        sqlx::query_scalar(r#"SELECT subject FROM bot_email_messages WHERE id = $1"#)
            .bind(data(&body)["id"].as_str().unwrap())
            .fetch_optional(&pool)
            .await
            .expect("row");
    assert_eq!(stored_subject.as_deref(), Some("Re: Launch question"));
    // Refusals.
    let (status, body) = post(
        &store,
        actor.clone(),
        "/rpc/mail/send",
        json!({ "mailboxId": fx.bot_no_addr, "to": ["a@b.test"], "subject": "S", "text": "T" }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["message"], "You don't have an email address yet.");
    let (status, body) = post(
        &store,
        actor.clone(),
        "/rpc/mail/send",
        json!({ "mailboxId": fx.bot, "to": ["a@b.test"], "text": "T", "inReplyToMessageId": "ghost" }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["message"], "No email with that id in your inbox.");
    let (status, body) = post(
        &store,
        actor.clone(),
        "/rpc/mail/send",
        json!({ "mailboxId": fx.bot, "to": ["a@b.test"], "text": "T" }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["message"], "Give the email a subject.");
    let (status, body) = post(
        &store,
        actor.clone(),
        "/rpc/mail/send",
        json!({ "mailboxId": fx.bot, "to": ["not-an-email"], "subject": "S", "text": "T" }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["message"], "Invalid recipient: not-an-email");
    let eleven: Vec<String> = (0..11).map(|i| format!("p{i}@x.test")).collect();
    let (status, body) = post(
        &store,
        actor.clone(),
        "/rpc/mail/send",
        json!({ "mailboxId": fx.bot, "to": eleven, "subject": "S", "text": "T" }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["message"], "Send to at most 10 people at once.");
    let _ = actor;
}

/// Acceptance 4 (C9): with keys, send stores sealed
/// fields that read back opened; a repeated
/// idempotency key at the repository refuses.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn send_sealed_and_idempotent_key() {
    let pool = connect().await;
    let fx = setup(&pool, "sendsealed", true).await;
    let ring = sealed_ring();
    let store = sealed_store(&pool, Arc::clone(&ring));
    let actor = actor_ctx(&fx, &fx.owner, &["mail"]);
    let (status, body) = post(
        &store,
        actor.clone(),
        "/rpc/mail/send",
        json!({ "mailboxId": fx.bot, "to": ["a@b.test"], "subject": "Sealed hello", "text": "sealed body" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let sealed_from: Option<String> =
        sqlx::query_scalar(r#"SELECT "fromAddress" FROM bot_email_messages WHERE id = $1"#)
            .bind(data(&body)["id"].as_str().unwrap())
            .fetch_optional(&pool)
            .await
            .expect("row");
    assert!(
        sealed_from
            .as_deref()
            .is_some_and(|v| v.starts_with("rkz1:")),
        "sealed: {sealed_from:?}"
    );
    // Reads back opened.
    let (status, body) = post(
        &store,
        actor.clone(),
        "/rpc/mail/threads",
        json!({ "folder": "sent", "search": "Sealed hello" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let threads = data(&body)["threads"].as_array().unwrap();
    assert_eq!(threads.len(), 1, "{body}");
    assert_eq!(threads[0]["subject"], "Sealed hello");
    // Repository idempotency: the same key twice refuses.
    let repo = BotMailRepository::with_keyring(pool.clone(), Some(Arc::clone(&ring)));
    let row_id = new_row_id();
    let first = repo
        .record_sent(
            &row_id,
            &fx.space,
            &fx.bot,
            "mailbot@mail.test",
            "Mailbot",
            &["a@b.test".to_owned()],
            &[],
            "Again subject",
            "again",
            None,
            "<x@mail.test>",
            &[],
            "sent:dup-key",
        )
        .await;
    assert!(first.is_ok(), "{first:?}");
    let second = repo
        .record_sent(
            &new_row_id(),
            &fx.space,
            &fx.bot,
            "mailbot@mail.test",
            "Mailbot",
            &["a@b.test".to_owned()],
            &[],
            "Again subject",
            "again",
            None,
            "<y@mail.test>",
            &[],
            "sent:dup-key",
        )
        .await;
    assert!(second.is_err(), "duplicate key refused: {second:?}");
    let _ = actor;
}
