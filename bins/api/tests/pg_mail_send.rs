//! MSG-19 acceptance 1-7 and 11: the shared send core
//! (checks, allowance reserve, transport) over a local
//! recording provider, plus the `mail/send` HTTP codes.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use rakazo_adapters::mailer::{EmulatorEmail, SharedMailer};
use rakazo_api::auth_guard::ActorContext;
use rakazo_api::mail_pg::{PgMailStore, router_with_store};
use rakazo_contracts::ids::Actor;
use rakazo_db::PgJobQueue;
use rakazo_db::bot_mail::{BotMailRepository, new_row_id};
use rakazo_db::bot_mail_send::{SendBotEmailInput, SendRefusal};
use serde_json::{Value, json};
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use tower::ServiceExt;

const DOMAIN: &str = "mail.test";

async fn connect() -> PgPool {
    let url = std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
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
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    )
}

struct Fx {
    own_email: String,
    space: String,
    space2: String,
    owner: String,
    bot: String,
    bot2: String,
    bot_no_addr: String,
}

async fn setup(pool: &PgPool, tag: &str) -> Fx {
    let run = uniq(tag);
    let space = format!("space_{run}");
    let space2 = format!("space2_{run}");
    let owner = format!("user_owner_{run}");
    let bot = format!("bot_{run}");
    let bot2 = format!("bot2_{run}");
    let bot_no_addr = format!("botna_{run}");
    let own_email = format!("Owner{run}@example.test");
    let stored_email = own_email.replace("@example.test", "@Example.Test");
    for org_id in [&space, &space2] {
        sqlx::query(
            r#"INSERT INTO organization (id, slug, name, "createdAt") VALUES ($1,$1,'Org',now())
               ON CONFLICT (id) DO NOTHING"#,
        )
        .bind(org_id)
        .execute(pool)
        .await
        .expect("org");
    }
    for space_id in [&space, &space2] {
        sqlx::query(
            r#"INSERT INTO spaces (id, "organizationId", name) VALUES ($1,$1,'Space')
               ON CONFLICT (id) DO NOTHING"#,
        )
        .bind(space_id)
        .execute(pool)
        .await
        .expect("space");
    }
    sqlx::query(
        r#"INSERT INTO "user" (id, name, email, timezone, "updatedAt", "emailVerified")
           VALUES ($1,'Owner',$2,'UTC',now(),TRUE)
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&owner)
    .bind(&stored_email)
    .execute(pool)
    .await
    .expect("user");
    for space_id in [&space, &space2] {
        let member = uniq("mem");
        sqlx::query(
            r#"INSERT INTO "member" (id, "organizationId", "userId", role, "createdAt")
               VALUES ($1,$2,$3,'member',now()) ON CONFLICT (id) DO NOTHING"#,
        )
        .bind(&member)
        .bind(space_id)
        .bind(&owner)
        .execute(pool)
        .await
        .expect("member");
    }
    for (bot_id, bot_space, name) in [
        (&bot, &space, "mailbot"),
        (&bot2, &space2, "otherbot"),
        (&bot_no_addr, &space, "quiet"),
    ] {
        sqlx::query(
            r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "updatedAt")
               VALUES ($1,$2,$3,$4,'blue','shared',now()) ON CONFLICT (id) DO NOTHING"#,
        )
        .bind(bot_id)
        .bind(bot_space)
        .bind(&owner)
        .bind(name)
        .execute(pool)
        .await
        .expect("bot");
    }
    for (name, bot_id) in [
        (format!("mailbot-{run}"), &bot),
        (format!("otherbot-{run}"), &bot2),
    ] {
        sqlx::query(
            r#"INSERT INTO bot_email_addresses (name, "botId") VALUES ($1,$2)
               ON CONFLICT (name) DO NOTHING"#,
        )
        .bind(&name)
        .bind(bot_id)
        .execute(pool)
        .await
        .expect("address");
    }
    Fx {
        own_email,
        space,
        space2,
        owner,
        bot,
        bot2,
        bot_no_addr,
    }
}

async fn seed_incoming(
    pool: &PgPool,
    fx: &Fx,
    id: &str,
    from_address: &str,
    verified: bool,
    age_secs: i64,
) {
    sqlx::query(
        r#"INSERT INTO bot_email_messages
             (id, "spaceId", "botId", key, "messageId", "threadId", "references",
              "fromAddress", "fromName", verified, sent, subject, text,
              "searchTokens", "receivedAt")
           VALUES ($1,$2,$3,$4,$5,NULL,$6,$7,'Sender',$8,FALSE,'Question','body',NULL,
                   now() - make_interval(secs => $9))
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(id)
    .bind(&fx.space)
    .bind(&fx.bot)
    .bind(format!("key:{id}"))
    .bind(format!("<{id}@sender.test>"))
    .bind(Vec::<String>::new())
    .bind(from_address)
    .bind(verified)
    .bind(age_secs as f64)
    .execute(pool)
    .await
    .expect("incoming row");
}

fn base_input(fx: &Fx) -> SendBotEmailInput {
    SendBotEmailInput {
        space_id: fx.space.clone(),
        user_id: fx.owner.clone(),
        bot_id: fx.bot.clone(),
        bot_space_id: fx.space.clone(),
        bot_user_id: fx.owner.clone(),
        bot_name: "mailbot".to_owned(),
        to: vec![fx.own_email.clone()],
        cc: Vec::new(),
        subject: Some("Hello".to_owned()),
        text: "body".to_owned(),
        in_reply_to_message_id: None,
        idempotency_key: None,
        secrets: Vec::new(),
    }
}

fn emulator() -> Arc<EmulatorEmail> {
    Arc::new(EmulatorEmail::new())
}

fn shared(emu: &Arc<EmulatorEmail>) -> SharedMailer {
    emu.clone()
}

async fn send(
    repo: &BotMailRepository,
    emu: &Arc<EmulatorEmail>,
    input: &SendBotEmailInput,
) -> Result<rakazo_db::bot_mail_send::SentMail, SendRefusal> {
    repo.send_bot_email(Some(&shared(emu)), Some(DOMAIN), input)
        .await
        .expect("send storage")
}

async fn set_allowed(pool: &PgPool, fx: &Fx, allowed: &[&str], replies: bool) {
    sqlx::query(
        r#"UPDATE "user" SET "botEmailAllowedRecipients" = $2,
           "botEmailRepliesEnabled" = $3 WHERE id = $1"#,
    )
    .bind(&fx.owner)
    .bind(allowed.iter().map(|a| a.to_string()).collect::<Vec<_>>())
    .bind(replies)
    .execute(pool)
    .await
    .expect("allowed update");
}

/// Acceptance 1 (S1): the check table, in order.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn check_table() {
    let pool = connect().await;
    let fx = setup(&pool, "chk").await;
    let repo = BotMailRepository::new(pool.clone());
    let emu = emulator();
    let provider = shared(&emu);
    // No provider or no domain.
    let refusal = repo
        .send_bot_email(None, Some(DOMAIN), &base_input(&fx))
        .await
        .expect("storage")
        .expect_err("refused");
    assert_eq!(
        (refusal.code, refusal.message.as_str()),
        ("not_configured", "This server can't send email.")
    );
    let refusal = repo
        .send_bot_email(Some(&provider), None, &base_input(&fx))
        .await
        .expect("storage")
        .expect_err("refused");
    assert_eq!(refusal.code, "not_configured");
    // Not the bot's owner in its space.
    let mut input = base_input(&fx);
    input.bot_user_id = "someone-else".to_owned();
    let refusal = send(&repo, &emu, &input).await.expect_err("refused");
    assert_eq!(
        (refusal.code, refusal.message.as_str()),
        ("forbidden", "Only the bot's owner can do that.")
    );
    // No recipient.
    let mut input = base_input(&fx);
    input.to.clear();
    let refusal = send(&repo, &emu, &input).await.expect_err("refused");
    assert_eq!(
        (refusal.code, refusal.message.as_str()),
        ("invalid_recipients", "Name at least one recipient.")
    );
    // Eleven at once.
    let mut input = base_input(&fx);
    input.to = (0..11).map(|i| format!("owner+{i}@example.test")).collect();
    let refusal = send(&repo, &emu, &input).await.expect_err("refused");
    assert_eq!(
        (refusal.code, refusal.message.as_str()),
        ("too_many_recipients", "Send to at most 10 people at once.")
    );
    // An invalid address names itself.
    let mut input = base_input(&fx);
    input.to = vec!["not-an-address".to_owned()];
    let refusal = send(&repo, &emu, &input).await.expect_err("refused");
    assert_eq!(
        (refusal.code, refusal.message.as_str()),
        ("invalid_recipients", "Invalid recipient: not-an-address")
    );
    // Empty and over-long bodies.
    let mut input = base_input(&fx);
    input.text = String::new();
    let refusal = send(&repo, &emu, &input).await.expect_err("refused");
    assert_eq!(refusal.code, "text_too_long");
    let mut input = base_input(&fx);
    input.text = "x".repeat(20_001);
    let refusal = send(&repo, &emu, &input).await.expect_err("refused");
    assert_eq!(
        (refusal.code, refusal.message.as_str()),
        (
            "text_too_long",
            "The email body is empty or exceeds the maximum length."
        )
    );
    // A bot with no address.
    let mut input = base_input(&fx);
    input.bot_id = fx.bot_no_addr.clone();
    let refusal = send(&repo, &emu, &input).await.expect_err("refused");
    assert_eq!(
        (refusal.code, refusal.message.as_str()),
        ("no_address", "You don't have an email address yet.")
    );
    // Nothing was delivered or reserved along the way.
    assert_eq!(emu.sent_count(), 0);
}

/// Acceptance 2 (S6): who may be written to.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn recipient_rules() {
    let pool = connect().await;
    let fx = setup(&pool, "rcp").await;
    let repo = BotMailRepository::new(pool.clone());
    let emu = emulator();
    // The local-part case is kept: a lower-case local part does not match
    // the stored Owner@Example.Test.
    let mut input = base_input(&fx);
    input.to = vec![fx.own_email.replacen("Owner", "OWNER", 1)];
    let refusal = send(&repo, &emu, &input)
        .await
        .expect_err("case before @ differs");
    assert_eq!(refusal.code, "recipient");
    // The domain case is ignored.
    let mut input = base_input(&fx);
    input.to = vec![
        fx.own_email
            .replacen("owner", "Owner", 1)
            .replace("@example.test", "@EXAMPLE.TEST"),
    ];
    assert!(send(&repo, &emu, &input).await.is_ok());
    // A foreign address is refused.
    let mut input = base_input(&fx);
    input.to = vec!["stranger@elsewhere.test".to_owned()];
    let refusal = send(&repo, &emu, &input).await.expect_err("refused");
    assert_eq!(
        (refusal.code, refusal.message.as_str()),
        (
            "recipient",
            "This recipient isn't approved for this account."
        )
    );
    // An allowed address passes.
    set_allowed(&pool, &fx, &["friend@elsewhere.test"], false).await;
    let mut input = base_input(&fx);
    input.to = vec!["friend@Elsewhere.Test".to_owned()];
    assert!(send(&repo, &emu, &input).await.is_ok());
}

/// Acceptance 3 (S6): reply senders.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn reply_sender_rules() {
    let pool = connect().await;
    let fx = setup(&pool, "rpl").await;
    let repo = BotMailRepository::new(pool.clone());
    let emu = emulator();
    set_allowed(&pool, &fx, &[], true).await;
    // Verified, 29 days old: allowed.
    let recent = uniq("recent");
    seed_incoming(
        &pool,
        &fx,
        &recent,
        "sender@elsewhere.test",
        true,
        29 * 86_400,
    )
    .await;
    let mut input = base_input(&fx);
    input.to = vec!["sender@elsewhere.test".to_owned()];
    input.in_reply_to_message_id = Some(recent);
    assert!(
        send(&repo, &emu, &input).await.is_ok(),
        "29-day verified reply"
    );
    // Verified, 31 days old: refused.
    let old = uniq("old");
    seed_incoming(&pool, &fx, &old, "sender@elsewhere.test", true, 31 * 86_400).await;
    let mut input = base_input(&fx);
    input.to = vec!["sender@elsewhere.test".to_owned()];
    input.in_reply_to_message_id = Some(old);
    assert_eq!(
        send(&repo, &emu, &input).await.expect_err("refused").code,
        "recipient"
    );
    // Unverified: refused.
    let unverified = uniq("unv");
    seed_incoming(&pool, &fx, &unverified, "sender@elsewhere.test", false, 60).await;
    let mut input = base_input(&fx);
    input.to = vec!["sender@elsewhere.test".to_owned()];
    input.in_reply_to_message_id = Some(unverified);
    assert_eq!(
        send(&repo, &emu, &input).await.expect_err("refused").code,
        "recipient"
    );
    // From this server's own domain: refused.
    let own = uniq("own");
    seed_incoming(&pool, &fx, &own, "peer@mail.test", true, 60).await;
    let mut input = base_input(&fx);
    input.to = vec!["peer@mail.test".to_owned()];
    input.in_reply_to_message_id = Some(own);
    assert_eq!(
        send(&repo, &emu, &input).await.expect_err("refused").code,
        "recipient"
    );
    // Replies switched off: refused.
    set_allowed(&pool, &fx, &[], false).await;
    let fresh = uniq("fresh");
    seed_incoming(&pool, &fx, &fresh, "sender@elsewhere.test", true, 60).await;
    let mut input = base_input(&fx);
    input.to = vec!["sender@elsewhere.test".to_owned()];
    input.in_reply_to_message_id = Some(fresh);
    assert_eq!(
        send(&repo, &emu, &input).await.expect_err("refused").code,
        "recipient"
    );
    // An unknown original.
    let mut input = base_input(&fx);
    input.in_reply_to_message_id = Some("ghost".to_owned());
    let refusal = send(&repo, &emu, &input).await.expect_err("refused");
    assert_eq!(
        (refusal.code, refusal.message.as_str()),
        ("reply_not_found", "No email with that id in your inbox.")
    );
}

fn to_n(fx: &Fx, count: usize) -> SendBotEmailInput {
    let mut input = base_input(fx);
    input.to = (0..count).map(|_| fx.own_email.clone()).collect();
    input
}

async fn send_count(pool: &PgPool, fx: &Fx) -> i64 {
    sqlx::query_scalar::<_, i64>(
        r#"SELECT COALESCE(SUM("recipientCount"),0)::bigint FROM bot_email_sends WHERE "userId" = $1"#,
    )
    .bind(&fx.owner)
    .fetch_one(pool)
    .await
    .expect("send count")
}

/// Acceptance 4 (S7): the rolling allowance.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn allowance_rules() {
    let pool = connect().await;
    let fx = setup(&pool, "allow").await;
    let repo = BotMailRepository::new(pool.clone());
    let emu = emulator();
    // 9 then 1 fills the allowance of 10.
    assert!(send(&repo, &emu, &to_n(&fx, 9)).await.is_ok());
    assert!(send(&repo, &emu, &to_n(&fx, 1)).await.is_ok());
    let refusal = send(&repo, &emu, &to_n(&fx, 1)).await.expect_err("over");
    assert_eq!(
        (refusal.code, refusal.message.as_str()),
        (
            "limit",
            "Your account has reached its email allowance for the last 24 hours. Try again later."
        )
    );
    // Rows older than 24 hours stop counting.
    sqlx::query(
        r#"UPDATE bot_email_sends SET "sentAt" = now() - interval '25 hours' WHERE "userId" = $1"#,
    )
    .bind(&fx.owner)
    .execute(&pool)
    .await
    .expect("age sends");
    assert!(send(&repo, &emu, &to_n(&fx, 1)).await.is_ok());
    // 9 + 2 does not fit.
    let fx2 = setup(&pool, "allow2").await;
    assert!(send(&repo, &emu, &to_n(&fx2, 9)).await.is_ok());
    assert_eq!(
        send(&repo, &emu, &to_n(&fx2, 2))
            .await
            .expect_err("refused")
            .code,
        "limit"
    );
    // Two sends at once never pass the limit: 6 + 6 against 10.
    let fx3 = setup(&pool, "allow3").await;
    let repo_a = BotMailRepository::new(pool.clone());
    let repo_b = BotMailRepository::new(pool.clone());
    let emu_a = emulator();
    let emu_b = emulator();
    let input_a = to_n(&fx3, 6);
    let input_b = to_n(&fx3, 6);
    let (res_a, res_b) = tokio::join!(
        send(&repo_a, &emu_a, &input_a),
        send(&repo_b, &emu_b, &input_b)
    );
    let oks = [res_a, res_b].iter().filter(|r| r.is_ok()).count();
    assert_eq!(oks, 1, "exactly one of the racing sends lands");
    assert!(send_count(&pool, &fx3).await <= 10);
    // A second bot in another space counts against the same account.
    sqlx::query(
        r#"UPDATE bot_email_sends SET "sentAt" = now() - interval '25 hours' WHERE "userId" = $1"#,
    )
    .bind(&fx.owner)
    .execute(&pool)
    .await
    .expect("age sends again");
    let mut input = to_n(&fx, 10);
    input.bot_id = fx.bot2.clone();
    input.space_id = fx.space2.clone();
    input.bot_space_id = fx.space2.clone();
    input.bot_name = "otherbot".to_owned();
    assert!(send(&repo, &emu, &input).await.is_ok());
    assert_eq!(
        send(&repo, &emu, &to_n(&fx, 1))
            .await
            .expect_err("refused")
            .code,
        "limit"
    );
}

/// Acceptance 5 (S10): a failed transport deletes the
/// mail row but keeps the allowance reservation.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn failed_send_keeps_reservation() {
    let pool = connect().await;
    let fx = setup(&pool, "fail").await;
    let repo = BotMailRepository::new(pool.clone());
    let emu = emulator();
    emu.fail_next_sends(1);
    let refusal = send(&repo, &emu, &to_n(&fx, 2)).await.expect_err("refused");
    assert_eq!(refusal.code, "send_failed");
    assert!(
        refusal.message.starts_with("Sending failed (")
            && refusal
                .message
                .ends_with("). It most likely did not go out."),
        "{}",
        refusal.message
    );
    let rows: i64 = sqlx::query_scalar(
        r#"SELECT count(*) FROM bot_email_messages WHERE "botId" = $1 AND sent"#,
    )
    .bind(&fx.bot)
    .fetch_one(&pool)
    .await
    .expect("mail rows");
    assert_eq!(rows, 0, "the failed mail row is gone");
    assert_eq!(send_count(&pool, &fx).await, 2, "the reservation stays");
    assert_eq!(emu.sent_count(), 0);
}

/// Acceptance 6 (S5): a stopped attempt is not resent.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn interrupted_attempt_not_resent() {
    let pool = connect().await;
    let fx = setup(&pool, "stop").await;
    let repo = BotMailRepository::new(pool.clone());
    let emu = emulator();
    let row_id = new_row_id();
    repo.record_sent(
        &row_id,
        &fx.space,
        &fx.bot,
        &format!("mailbot-{}@{}", run_suffix(&fx.bot), DOMAIN),
        "mailbot",
        std::slice::from_ref(&fx.own_email),
        &[],
        "First try",
        "body",
        None,
        &format!("<{row_id}@{DOMAIN}>"),
        &[],
        "sent:effect-1",
    )
    .await
    .expect("prior row");
    let mut input = to_n(&fx, 1);
    input.idempotency_key = Some("effect-1".to_owned());
    let refusal = send(&repo, &emu, &input).await.expect_err("refused");
    assert_eq!(refusal.code, "interrupted");
    assert_eq!(
        refusal.message,
        "An earlier attempt to send this email was interrupted and may or may not have gone out. Tell your owner instead of sending it again."
    );
    assert_eq!(refusal.existing_id.as_deref(), Some(row_id.as_str()));
    assert_eq!(emu.sent_count(), 0, "nothing was sent again");
}

fn run_suffix(bot_id: &str) -> &str {
    bot_id.strip_prefix("bot_").unwrap_or(bot_id)
}

/// Acceptance 7 (S4, S8): headers and Reply-To.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn headers_and_reply_to() {
    let pool = connect().await;
    let fx = setup(&pool, "hdr").await;
    let repo = BotMailRepository::new(pool.clone());
    let emu = emulator();
    set_allowed(&pool, &fx, &["sender@elsewhere.test"], true).await;
    let original = uniq("orig");
    sqlx::query(
        r#"INSERT INTO bot_email_messages
             (id, "spaceId", "botId", key, "messageId", "threadId", "references",
              "fromAddress", "fromName", verified, sent, subject, text,
              "searchTokens", "receivedAt")
           VALUES ($1,$2,$3,$4,'<orig@sender.test>','thread-1',$5,
                   'sender@elsewhere.test','Sender',TRUE,FALSE,'Question','body',NULL,now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&original)
    .bind(&fx.space)
    .bind(&fx.bot)
    .bind(format!("key:{original}"))
    .bind(
        (0..20)
            .map(|i| format!("<r{i}@sender.test>"))
            .collect::<Vec<_>>(),
    )
    .execute(&pool)
    .await
    .expect("original row");
    let mut input = base_input(&fx);
    input.subject = None;
    input.to = vec!["sender@elsewhere.test".to_owned()];
    input.in_reply_to_message_id = Some(original.clone());
    let sent = send(&repo, &emu, &input).await.expect("reply sends");
    assert_eq!(sent.thread_id, "thread-1");
    let delivered = emu.sent();
    assert_eq!(delivered.len(), 1);
    let email = &delivered[0];
    assert!(
        email
            .from
            .as_deref()
            .unwrap_or_default()
            .contains("@mail.test"),
        "{:?}",
        email.from
    );
    assert_eq!(email.headers.get("Message-ID"), Some(&sent.message_id));
    assert_eq!(
        email.headers.get("In-Reply-To").map(String::as_str),
        Some("<orig@sender.test>")
    );
    let references = email.headers.get("References").expect("references");
    assert!(references.ends_with("<orig@sender.test>"), "{references}");
    assert_eq!(references.split(' ').count(), 20, "the last 20 references");
    let expected_reply_to = format!("mailbot-{}+t.thread-1@{DOMAIN}", run_suffix(&fx.bot));
    assert_eq!(email.reply_to.as_deref(), Some(expected_reply_to.as_str()));
    assert_eq!(email.subject, "Re: Question");
    // A thread id too long for Reply-To falls back to the plain address.
    let long_thread = "t".repeat(80);
    let long_original = uniq("longorig");
    sqlx::query(
        r#"INSERT INTO bot_email_messages
             (id, "spaceId", "botId", key, "messageId", "threadId", "references",
              "fromAddress", "fromName", verified, sent, subject, text,
              "searchTokens", "receivedAt")
           VALUES ($1,$2,$3,$4,'<long@sender.test>',$5,ARRAY[]::text[],
                   'sender@elsewhere.test','Sender',TRUE,FALSE,'Question','body',NULL,now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&long_original)
    .bind(&fx.space)
    .bind(&fx.bot)
    .bind(format!("key:{long_original}"))
    .bind(&long_thread)
    .execute(&pool)
    .await
    .expect("long original");
    let mut input = base_input(&fx);
    input.to = vec!["sender@elsewhere.test".to_owned()];
    input.in_reply_to_message_id = Some(long_original);
    assert!(send(&repo, &emu, &input).await.is_ok());
    let delivered = emu.sent();
    assert_eq!(delivered.len(), 2);
    let expected_plain = format!("mailbot-{}@{DOMAIN}", run_suffix(&fx.bot));
    assert_eq!(
        delivered[1].reply_to.as_deref(),
        Some(expected_plain.as_str())
    );
}

fn actor_ctx(fx: &Fx, user: &str) -> ActorContext {
    ActorContext {
        actor: Actor {
            user_id: rakazo_contracts::ids::Id::new(user.to_owned()).unwrap(),
            space_id: rakazo_contracts::ids::Id::new(fx.space.clone()).unwrap(),
            email: format!("{user}@example.test"),
            is_deployment_owner: false,
        },
        session_id: Some("session_1".into()),
        space_paused: Some(false),
        user_labs: vec!["mail".to_owned()],
        browser_session_cookie: None,
        native_session_id: None,
    }
}

/// Acceptance 11 (S11): `mail/send` error codes.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn http_send_codes() {
    let pool = connect().await;
    let fx = setup(&pool, "http").await;
    let emu = emulator();
    let store = Arc::new(
        PgMailStore::with_parts(
            BotMailRepository::new(pool.clone()),
            Vec::new(),
            Some(DOMAIN.to_owned()),
        )
        .with_email_provider(Some(shared(&emu)))
        .with_deployment_labs(Vec::new()),
    );
    let actor = actor_ctx(&fx, &fx.owner);
    let post = |body: Value| {
        let app = router_with_store(store.clone(), None).layer(axum::Extension(actor.clone()));
        async move {
            let response = app
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/rpc/mail/send")
                        .header("content-type", "application/json")
                        .body(Body::from(
                            serde_json::to_vec(&json!({ "json": body })).unwrap(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = response.status();
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            (
                status,
                serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null),
            )
        }
    };
    // A good send answers with the sent mail.
    let (status, body) = post(json!({
        "mailboxId": fx.bot, "to": [fx.own_email.as_str()], "subject": "Hi", "text": "body",
    }))
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["json"]["id"].as_str().is_some(), "{body}");
    // An unknown original is NOT_FOUND.
    let (status, body) = post(json!({
        "mailboxId": fx.bot, "to": [fx.own_email.as_str()], "text": "body",
        "inReplyToMessageId": "ghost",
    }))
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["message"], "No email with that id in your inbox.");
    // A foreign recipient is BAD_REQUEST with the core text.
    let (status, body) = post(json!({
        "mailboxId": fx.bot, "to": ["stranger@elsewhere.test"], "subject": "Hi", "text": "body",
    }))
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(
        body["message"],
        "This recipient isn't approved for this account."
    );
    // A failed transport is an internal error.
    emu.fail_next_sends(1);
    let (status, body) = post(json!({
        "mailboxId": fx.bot, "to": [fx.own_email.as_str()], "subject": "Hi", "text": "body",
    }))
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert!(
        body["message"]
            .as_str()
            .unwrap_or_default()
            .starts_with("Sending failed ("),
        "{body}"
    );
}
