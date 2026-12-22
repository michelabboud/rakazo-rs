//! MSG-19 acceptance 8-14: the four email tools
//! (`read_email`, `delete_email`, `claim_email_address`,
//! `send_email`) through the executor, and the offer
//! flags at turn load.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use rakazo_adapters::mailer::{EmulatorEmail, SharedMailer};
use rakazo_adapters::types::AbortSignal;
use rakazo_adapters::types::BoxFuture;
use rakazo_db::PgJobQueue;
use rakazo_db::external_effects::EffectRow;
use rakazo_worker::run_tools::context::{
    RunLease, RunScope, RunSource, RunToolContext, RunToolScope, ToolDeps,
};
use rakazo_worker::run_tools::email;
use rakazo_worker::run_tools::execute::{CallGate, Decision, RunToolExecutor};
use rakazo_worker::run_tools::occurrence::Occurrences;
use rakazo_worker::run_tools::registry::{Registry, ToolRegistrar};
use rakazo_worker::run_tools::reply::PreparedCall;
use serde_json::{Value, json};
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;

const DOMAIN: &str = "mail.test";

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

/// The tools read the domain and the provider from the
/// process environment (as `deps` is built in main).
fn set_env() {
    // SAFETY: the suite runs with --test-threads=1 and no other
    // thread reads these variables concurrently.
    unsafe {
        std::env::set_var("INBOUND_EMAIL_DOMAIN", DOMAIN);
        std::env::set_var("BOT_EMAIL_SMTP_URL", "smtp://127.0.0.1:2525");
    }
}

fn clear_env(name: &str) {
    // SAFETY: as above, single-threaded suite runs only.
    unsafe {
        std::env::remove_var(name);
    }
}

struct Fx {
    space: String,
    owner: String,
    other: String,
    bot: String,
    bot_no_addr: String,
    run_id: String,
    run_id_no_addr: String,
    thread_id: String,
}

async fn setup(pool: &PgPool, tag: &str, with_address: bool) -> Fx {
    set_env();
    let run = uniq(tag);
    let space = format!("space_{run}");
    let owner = format!("user_owner_{run}");
    let other = format!("user_other_{run}");
    let bot = format!("bot_{run}");
    let bot_no_addr = format!("botna_{run}");
    let thread_id = format!("thread_{run}");
    let run_id = format!("run_{run}");
    let run_id_no_addr = format!("runna_{run}");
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
    for user in [&owner, &other] {
        sqlx::query(
            r#"INSERT INTO "user" (id, name, email, timezone, "updatedAt", "emailVerified",
               "botEmailAllowedRecipients")
               VALUES ($1,'User',$2,'UTC',now(),TRUE,ARRAY['friend@elsewhere.test'])
               ON CONFLICT (id) DO NOTHING"#,
        )
        .bind(user)
        .bind(format!("{user}@example.test"))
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
    for (bot_id, name) in [(&bot, "mailbot"), (&bot_no_addr, "quiet")] {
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
    sqlx::query(
        r#"INSERT INTO threads (id, "spaceId", "userId", "botId", "createdAt")
           VALUES ($1,$2,$3,$4,now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&thread_id)
    .bind(&space)
    .bind(&owner)
    .bind(&bot)
    .execute(pool)
    .await
    .expect("thread");
    seed_run(pool, &space, &bot, &thread_id, &run_id, &owner).await;
    seed_run(
        pool,
        &space,
        &bot_no_addr,
        &thread_id,
        &run_id_no_addr,
        &owner,
    )
    .await;
    Fx {
        space,
        owner,
        other,
        bot,
        bot_no_addr,
        run_id,
        run_id_no_addr,
        thread_id,
    }
}

/// One canonical running run with its task and attempt
/// (effect tools claim against it).
async fn seed_run(
    pool: &PgPool,
    space: &str,
    bot_id: &str,
    thread_id: &str,
    run_id: &str,
    owner: &str,
) {
    let task_id = format!("task_{run_id}");
    sqlx::query(
        r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "updatedAt")
           VALUES ($1,$2,$3,$4,$5,'p','running',now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&task_id)
    .bind(space)
    .bind(bot_id)
    .bind(thread_id)
    .bind(owner)
    .execute(pool)
    .await
    .expect("task");
    sqlx::query(
        r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId",
             status, trigger, "leaseOwner", "leaseFence", "updatedAt")
           VALUES ($1,$2,$3,$4,$5,$6,'running','user','worker-test',7,now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(run_id)
    .bind(space)
    .bind(bot_id)
    .bind(thread_id)
    .bind(&task_id)
    .bind(owner)
    .execute(pool)
    .await
    .expect("run");
    sqlx::query(
        r#"INSERT INTO attempts (id, "runId", fence, status, "startedAt")
           VALUES ($1,$2,7,'running',now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(format!("attempt_{run_id}"))
    .bind(run_id)
    .execute(pool)
    .await
    .expect("attempt");
}

#[allow(clippy::too_many_arguments)]
async fn seed_mail(
    pool: &PgPool,
    fx: &Fx,
    bot_id: &str,
    id: &str,
    subject: &str,
    text: &str,
    from_address: &str,
    sent: bool,
    age_secs: i64,
    attachments: Value,
) {
    sqlx::query(
        r#"INSERT INTO bot_email_messages
             (id, "spaceId", "botId", key, "messageId", "threadId", "references",
              "fromAddress", "fromName", "to", cc, verified, sent, subject, text,
              "searchTokens", attachments, "receivedAt")
           VALUES ($1,$2,$3,$4,$5,NULL,$6,$7,'Sender',$8,$9,TRUE,$10,$11,$12,NULL,$13,
                   now() - make_interval(secs => $14))
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(id)
    .bind(&fx.space)
    .bind(bot_id)
    .bind(format!("key:{id}"))
    .bind(format!("<{id}@sender.test>"))
    .bind(Vec::<String>::new())
    .bind(from_address)
    .bind(vec![format!("inbox-{id}@{DOMAIN}")])
    .bind(Vec::<String>::new())
    .bind(sent)
    .bind(subject)
    .bind(text)
    .bind(attachments)
    .bind(age_secs as f64)
    .execute(pool)
    .await
    .expect("mail row");
}

#[derive(Clone)]
struct Knobs {
    user_id: String,
    trigger: String,
    flags: (bool, bool, bool),
    secrets: Vec<String>,
    run_id: Option<String>,
}

fn default_knobs(fx: &Fx) -> Knobs {
    Knobs {
        user_id: fx.owner.clone(),
        trigger: "user".to_owned(),
        flags: (true, true, true),
        secrets: Vec::new(),
        run_id: None,
    }
}

async fn make_executor(
    pool: &PgPool,
    fx: &Fx,
    emu: &Arc<EmulatorEmail>,
    bot_id: &str,
    knobs: &Knobs,
) -> (Arc<RunToolExecutor>, Arc<RunToolContext>, AbortSignal) {
    let provider: SharedMailer = emu.clone();
    let deps = ToolDeps::from_pool(pool.clone(), None).with_email_provider(Some(provider));
    let mut registrar = ToolRegistrar::default();
    email::register(&mut registrar, &deps);
    let (email_inbox, email_send, email_claim) = knobs.flags;
    let scope = RunToolScope {
        run: RunScope {
            run_id: knobs.run_id.clone().unwrap_or_else(|| fx.run_id.clone()),
            task_id: None,
            attempt_id: Some(format!(
                "attempt_{}",
                knobs.run_id.clone().unwrap_or_else(|| fx.run_id.clone())
            )),
            space_id: fx.space.clone(),
            organization_id: fx.space.clone(),
            bot_id: bot_id.to_owned(),
            bot_name: "mailbot".to_owned(),
            bot_owner_id: fx.owner.clone(),
            user_id: knobs.user_id.clone(),
            thread_id: fx.thread_id.clone(),
            group_id: None,
            private_member_id: None,
            trigger: knobs.trigger.clone(),
            routine_id: None,
            source_message_id: None,
            client_nonce: None,
            timezone: None,
        },
        source: RunSource::OwnerStarted,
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
        team_chat_broadcast: false,
        team_chat_links: false,
        team_chat_delete: false,
        email_inbox,
        email_send,
        email_claim,
    };
    let signal = AbortSignal::new();
    let ctx = Arc::new(RunToolContext::new(
        deps,
        scope,
        signal.clone(),
        BTreeSet::new(),
    ));
    if !knobs.secrets.is_empty() {
        ctx.add_secrets(knobs.secrets.clone());
    }
    let registry = Registry::build(registrar, Arc::clone(&ctx))
        .await
        .expect("registry builds");
    ctx.set_offered(registry.offered.clone());
    let executor = Arc::new(RunToolExecutor::new(
        ctx.clone(),
        Arc::new(registry),
        Arc::new(Occurrences::new()),
        Arc::new(RunGate),
    ));
    (executor, ctx, signal)
}

/// A gate that runs every call without a person (the
/// production gate judges approval rules; `send_email`
/// and `delete_email` ride it like every effect tool).
struct RunGate;

impl CallGate for RunGate {
    fn decide<'a>(
        &'a self,
        _ctx: Arc<RunToolContext>,
        _prepared: &'a PreparedCall,
        _row: Option<&'a EffectRow>,
        _execution_id: &'a str,
    ) -> BoxFuture<'a, Decision> {
        Box::pin(async move { Decision::Run { reviewed: false } })
    }

    fn needs_person(
        &self,
        _ctx: &RunToolContext,
        _prepared: &PreparedCall,
        _spec: &rakazo_worker::run_tools::registry::ToolSpec,
        _execution_id: &str,
    ) -> bool {
        false
    }
}

async fn invoke(executor: &Arc<RunToolExecutor>, name: &str, args: Value) -> Value {
    let callback = executor.callback();
    callback(
        name.to_owned(),
        args,
        format!("exec-{}", uniq("c")),
        None,
        None,
    )
    .await
    .expect("tool callback")
}

async fn flags_for(pool: &PgPool, input: email::OfferInput<'_>) -> (bool, bool, bool) {
    let mut conn = pool.acquire().await.expect("conn");
    email::offer_flags(&mut conn, &input)
        .await
        .expect("offer flags")
}

fn offer_input<'a>(fx: &'a Fx, bot_id: &'a str) -> email::OfferInput<'a> {
    email::OfferInput {
        bot_id,
        user_id: &fx.owner,
        bot_owner_id: &fx.owner,
        trigger: "user",
        group_id: None,
        outside: false,
        non_owner_chat: false,
        owner_started: true,
    }
}

/// Acceptance 8 (S12): the offer table.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn offer_table() {
    let pool = connect().await;
    let fx = setup(&pool, "offer", true).await;
    // Address held, owner's own run: mailbox and send, no claim.
    let input = offer_input(&fx, &fx.bot);
    assert_eq!(flags_for(&pool, input).await, (true, true, false));
    // A bot_message trigger closes the inbox.
    let mut input = offer_input(&fx, &fx.bot);
    input.trigger = "bot_message";
    assert_eq!(flags_for(&pool, input).await, (false, false, false));
    // A group closes it.
    let mut input = offer_input(&fx, &fx.bot);
    input.group_id = Some("group-1");
    assert_eq!(flags_for(&pool, input).await, (false, false, false));
    // Another person's run closes it.
    let mut input = offer_input(&fx, &fx.bot);
    input.user_id = &fx.other;
    assert_eq!(flags_for(&pool, input).await, (false, false, false));
    // A non-owner chat closes it.
    let mut input = offer_input(&fx, &fx.bot);
    input.non_owner_chat = true;
    assert_eq!(flags_for(&pool, input).await, (false, false, false));
    // No address in the owner's own started chat: claiming opens the
    // mailbox too.
    let input = offer_input(&fx, &fx.bot_no_addr);
    assert_eq!(flags_for(&pool, input).await, (true, true, true));
    // Not owner-started: no claim.
    let mut input = offer_input(&fx, &fx.bot_no_addr);
    input.owner_started = false;
    assert_eq!(flags_for(&pool, input).await, (false, false, false));
    // Outside (a messaging channel): no claim.
    let mut input = offer_input(&fx, &fx.bot_no_addr);
    input.outside = true;
    assert_eq!(flags_for(&pool, input).await, (false, false, false));
    // Without a provider, send is not offered.
    clear_env("BOT_EMAIL_SMTP_URL");
    let input = offer_input(&fx, &fx.bot);
    assert_eq!(flags_for(&pool, input).await, (true, false, false));
    set_env();
    // Without a domain, nothing is offered.
    clear_env("INBOUND_EMAIL_DOMAIN");
    let input = offer_input(&fx, &fx.bot);
    assert_eq!(flags_for(&pool, input).await, (false, false, false));
    let input = offer_input(&fx, &fx.bot_no_addr);
    assert_eq!(flags_for(&pool, input).await, (false, false, false));
    set_env();
}

/// Acceptance 8 (S13): every tool refuses another
/// person's run.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn non_owner_refused() {
    let pool = connect().await;
    let fx = setup(&pool, "nowner", true).await;
    let emu = Arc::new(EmulatorEmail::new());
    let mut knobs = default_knobs(&fx);
    knobs.user_id = fx.other.clone();
    let (executor, _ctx, _signal) = make_executor(&pool, &fx, &emu, &fx.bot, &knobs).await;
    for (name, args) in [
        ("read_email", json!({})),
        ("delete_email", json!({ "ids": ["x"] })),
        (
            "send_email",
            json!({ "to": ["friend@elsewhere.test"], "subject": "s", "text": "t" }),
        ),
    ] {
        let answer = invoke(&executor, name, args).await;
        assert_eq!(
            answer,
            json!({ "error": "Only the bot's owner can do that." }),
            "{name}: {answer}"
        );
    }
    let mut claim_knobs = knobs.clone();
    claim_knobs.run_id = Some(fx.run_id_no_addr.clone());
    let (executor, _ctx, _signal) =
        make_executor(&pool, &fx, &emu, &fx.bot_no_addr, &claim_knobs).await;
    let answer = invoke(
        &executor,
        "claim_email_address",
        json!({ "name": "some-name" }),
    )
    .await;
    assert_eq!(
        answer,
        json!({ "error": "Only the bot's owner can do that." }),
        "{answer}"
    );
    assert_eq!(emu.sent_count(), 0);
}

/// Acceptance 9 (S14, S15, S19): secrets never leave.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn secrets_never_leave() {
    let pool = connect().await;
    let fx = setup(&pool, "secret", true).await;
    let emu = Arc::new(EmulatorEmail::new());
    let mut knobs = default_knobs(&fx);
    knobs.secrets = vec!["hunter2-secret".to_owned()];
    let (executor, _ctx, _signal) = make_executor(&pool, &fx, &emu, &fx.bot, &knobs).await;
    // A secret in a recipient address.
    let answer = invoke(
        &executor,
        "send_email",
        json!({
            "to": ["hunter2-secret@elsewhere.test"],
            "subject": "s", "text": "t",
        }),
    )
    .await;
    assert_eq!(
        answer,
        json!({ "error": "A recipient's address contains a secret. Don't send it." }),
        "{answer}"
    );
    // A secret in subject and text is removed before sending.
    let answer = invoke(
        &executor,
        "send_email",
        json!({
            "to": ["friend@elsewhere.test"],
            "subject": "the code hunter2-secret here",
            "text": "the code is hunter2-secret ok",
        }),
    )
    .await;
    assert_eq!(answer["sent"], json!(true), "{answer}");
    let delivered = emu.sent();
    assert_eq!(delivered.len(), 1);
    assert!(
        !delivered[0].subject.contains("hunter2"),
        "{}",
        delivered[0].subject
    );
    assert!(
        !delivered[0].text.contains("hunter2"),
        "{}",
        delivered[0].text
    );
    assert!(
        delivered[0].text.contains("[redacted]"),
        "{}",
        delivered[0].text
    );
    // A secret split across the page border is masked whole first.
    let id = uniq("border");
    let text = format!("{}hunter2-secret{}", "a".repeat(7_995), "b".repeat(100));
    seed_mail(
        &pool,
        &fx,
        &fx.bot,
        &id,
        "Border",
        &text,
        "sender@elsewhere.test",
        false,
        10,
        json!([]),
    )
    .await;
    let page = invoke(&executor, "read_email", json!({ "id": id })).await;
    assert_eq!(page["untrusted"], json!(true), "{page}");
    let first = page["email"]["text"].as_str().expect("text");
    assert!(!first.contains("hunter2"), "page one leaks the secret");
    assert_eq!(page["email"]["nextTextOffset"], json!(8_000), "{page}");
    let page = invoke(
        &executor,
        "read_email",
        json!({ "id": id, "textOffset": 8_000 }),
    )
    .await;
    let second = page["email"]["text"].as_str().expect("text");
    assert!(!second.contains("hunter2"), "page two leaks the secret");
}

/// Acceptance 10 (S15): pages of a 20,000 character mail.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn text_pages() {
    let pool = connect().await;
    let fx = setup(&pool, "pages", true).await;
    let emu = Arc::new(EmulatorEmail::new());
    let (executor, _ctx, _signal) =
        make_executor(&pool, &fx, &emu, &fx.bot, &default_knobs(&fx)).await;
    let id = uniq("big");
    seed_mail(
        &pool,
        &fx,
        &fx.bot,
        &id,
        "Big",
        &"x".repeat(20_000),
        "sender@elsewhere.test",
        false,
        10,
        json!([]),
    )
    .await;
    let page = invoke(&executor, "read_email", json!({ "id": id })).await;
    let email = &page["email"];
    assert_eq!(email["text"].as_str().unwrap().len(), 8_000, "{page}");
    assert_eq!(email["nextTextOffset"], json!(8_000), "{page}");
    assert_eq!(email["verified"], json!(true), "{page}");
    assert!(email.get("sent").is_none(), "{page}");
    let page = invoke(
        &executor,
        "read_email",
        json!({ "id": id, "textOffset": 8_000 }),
    )
    .await;
    assert_eq!(
        page["email"]["text"].as_str().unwrap().len(),
        8_000,
        "{page}"
    );
    assert_eq!(page["email"]["nextTextOffset"], json!(16_000), "{page}");
    let page = invoke(
        &executor,
        "read_email",
        json!({ "id": id, "textOffset": 16_000 }),
    )
    .await;
    assert_eq!(
        page["email"]["text"].as_str().unwrap().len(),
        4_000,
        "{page}"
    );
    assert!(page["email"].get("nextTextOffset").is_none(), "{page}");
}

/// Acceptance 11 (S16, S17): following `since` twice
/// loses nothing; search returns only matches.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn since_twice_and_search() {
    let pool = connect().await;
    let fx = setup(&pool, "since", true).await;
    let emu = Arc::new(EmulatorEmail::new());
    let (executor, _ctx, _signal) =
        make_executor(&pool, &fx, &emu, &fx.bot, &default_knobs(&fx)).await;
    let ids: Vec<String> = ["one", "two", "three"]
        .iter()
        .enumerate()
        .map(|(index, name)| {
            let id = uniq(name);
            let _ = index;
            id
        })
        .collect();
    for (index, (id, subject)) in ids
        .iter()
        .zip(["alpha note", "beta note", "gamma note"])
        .enumerate()
    {
        seed_mail(
            &pool,
            &fx,
            &fx.bot,
            id,
            subject,
            "body text",
            "sender@elsewhere.test",
            false,
            (300 - index * 100) as i64,
            json!([]),
        )
        .await;
    }
    let subjects = |answer: &Value| -> Vec<String> {
        answer["emails"]
            .as_array()
            .expect("emails")
            .iter()
            .map(|row| row["subject"].as_str().unwrap_or_default().to_owned())
            .collect()
    };
    // Newest first by default.
    let answer = invoke(&executor, "read_email", json!({})).await;
    assert_eq!(answer["untrusted"], json!(true), "{answer}");
    assert_eq!(
        subjects(&answer),
        vec!["gamma note", "beta note", "alpha note"],
        "{answer}"
    );
    assert!(answer["nextSince"].as_str().is_some(), "{answer}");
    // Oldest first after since, in two hops without loss.
    let first = invoke(
        &executor,
        "read_email",
        json!({ "since": "1970-01-01T00:00:00Z", "limit": 2 }),
    )
    .await;
    assert_eq!(subjects(&first), vec!["alpha note", "beta note"], "{first}");
    let next_since = first["nextSince"].as_str().expect("nextSince").to_owned();
    let second = invoke(&executor, "read_email", json!({ "since": next_since })).await;
    assert_eq!(subjects(&second), vec!["gamma note"], "{second}");
    // Search narrows to the match.
    let answer = invoke(&executor, "read_email", json!({ "query": "beta" })).await;
    assert_eq!(subjects(&answer), vec!["beta note"], "{answer}");
    let answer = invoke(&executor, "read_email", json!({ "query": "zzz-nomatch" })).await;
    assert_eq!(subjects(&answer), Vec::<String>::new(), "{answer}");
}

/// Acceptance 12 (S18): waiting for mail.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn wait_for_mail() {
    let pool = connect().await;
    let fx = setup(&pool, "wait", true).await;
    let emu = Arc::new(EmulatorEmail::new());
    // Mail arrives while waiting.
    let (executor, _ctx, _signal) =
        make_executor(&pool, &fx, &emu, &fx.bot, &default_knobs(&fx)).await;
    let waiting = tokio::spawn({
        let executor = executor.clone();
        async move { invoke(&executor, "read_email", json!({ "waitSeconds": 30 })).await }
    });
    tokio::time::sleep(Duration::from_millis(400)).await;
    let arrived = uniq("arrived");
    seed_mail(
        &pool,
        &fx,
        &fx.bot,
        &arrived,
        "Arrived",
        "body",
        "sender@elsewhere.test",
        false,
        0,
        json!([]),
    )
    .await;
    let answer = tokio::time::timeout(Duration::from_secs(15), waiting)
        .await
        .expect("wait returns")
        .expect("task");
    assert_eq!(
        answer["emails"].as_array().map(Vec::len),
        Some(1),
        "{answer}"
    );
    assert_eq!(answer["emails"][0]["subject"], "Arrived", "{answer}");
    // The bot's own sent mail does not end the wait.
    let fx2 = setup(&pool, "waitown", true).await;
    let (executor, _ctx, _signal) =
        make_executor(&pool, &fx2, &emu, &fx2.bot, &default_knobs(&fx2)).await;
    seed_mail(
        &pool,
        &fx2,
        &fx2.bot,
        &uniq("sentonly"),
        "Mine",
        "body",
        "me@mail.test",
        true,
        0,
        json!([]),
    )
    .await;
    let started = std::time::Instant::now();
    let answer = tokio::time::timeout(
        Duration::from_secs(15),
        invoke(&executor, "read_email", json!({ "waitSeconds": 4 })),
    )
    .await
    .expect("wait returns");
    assert!(
        started.elapsed() >= Duration::from_millis(3_500),
        "{answer}"
    );
    assert_eq!(
        answer["emails"].as_array().map(Vec::len),
        Some(0),
        "{answer}"
    );
    // Stopping ends the wait.
    let fx3 = setup(&pool, "waitstop", true).await;
    let (executor, _ctx, signal) =
        make_executor(&pool, &fx3, &emu, &fx3.bot, &default_knobs(&fx3)).await;
    let waiting = tokio::spawn({
        let executor = executor.clone();
        async move { invoke(&executor, "read_email", json!({ "waitSeconds": 60 })).await }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    signal.abort();
    let answer = tokio::time::timeout(Duration::from_secs(10), waiting)
        .await
        .expect("wait returns after abort")
        .expect("task");
    assert_eq!(
        answer["emails"].as_array().map(Vec::len),
        Some(0),
        "{answer}"
    );
}

/// Acceptance 13 (S20): delete keeps sent mail and
/// other bots' mail.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn delete_email_rules() {
    let pool = connect().await;
    let fx = setup(&pool, "del", true).await;
    let emu = Arc::new(EmulatorEmail::new());
    let (executor, _ctx, _signal) =
        make_executor(&pool, &fx, &emu, &fx.bot, &default_knobs(&fx)).await;
    let received = uniq("recv");
    let sent = uniq("sent");
    let other_bots = uniq("otherbot");
    seed_mail(
        &pool,
        &fx,
        &fx.bot,
        &received,
        "In",
        "body",
        "sender@elsewhere.test",
        false,
        10,
        json!([]),
    )
    .await;
    seed_mail(
        &pool,
        &fx,
        &fx.bot,
        &sent,
        "Out",
        "body",
        "me@mail.test",
        true,
        10,
        json!([]),
    )
    .await;
    seed_mail(
        &pool,
        &fx,
        &fx.bot_no_addr,
        &other_bots,
        "Theirs",
        "body",
        "sender@elsewhere.test",
        false,
        10,
        json!([]),
    )
    .await;
    let answer = invoke(
        &executor,
        "delete_email",
        json!({ "ids": [received, sent, other_bots] }),
    )
    .await;
    assert_eq!(answer, json!({ "deleted": 1 }), "{answer}");
    let answer = invoke(&executor, "read_email", json!({ "id": sent })).await;
    assert_eq!(answer["email"]["sent"], json!(true), "{answer}");
}

/// Acceptance 14 (S21): claiming an address.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn claim_rules() {
    let pool = connect().await;
    let fx = setup(&pool, "claim", false).await;
    let emu = Arc::new(EmulatorEmail::new());
    let suffix = fx.bot.strip_prefix("bot_").unwrap_or(&fx.bot).to_owned();
    let mut claim_knobs = default_knobs(&fx);
    claim_knobs.run_id = Some(fx.run_id_no_addr.clone());
    let (executor, _ctx, _signal) =
        make_executor(&pool, &fx, &emu, &fx.bot_no_addr, &claim_knobs).await;
    let name = format!("chief-{suffix}");
    let answer = invoke(
        &executor,
        "claim_email_address",
        json!({ "name": format!("  {name} ") }),
    )
    .await;
    assert_eq!(answer["address"], format!("{name}@{DOMAIN}"), "{answer}");
    // The same name again is fine.
    let answer = invoke(
        &executor,
        "claim_email_address",
        json!({ "name": name.clone() }),
    )
    .await;
    assert_eq!(answer["address"], format!("{name}@{DOMAIN}"), "{answer}");
    // Another name is refused, with the current address.
    let answer = invoke(
        &executor,
        "claim_email_address",
        json!({ "name": format!("other-{suffix}") }),
    )
    .await;
    assert_eq!(
        answer["error"], "You already have an address, and it can't change.",
        "{answer}"
    );
    assert_eq!(answer["address"], format!("{name}@{DOMAIN}"), "{answer}");
    // A reserved name.
    let answer = invoke(&executor, "claim_email_address", json!({ "name": "admin" })).await;
    assert_eq!(answer["error"], "That address isn't available", "{answer}");
    // A second bot racing for one name: exactly one wins.
    let bot2 = format!("bot2_{suffix}");
    sqlx::query(
        r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "updatedAt")
           VALUES ($1,$2,$3,'rival','blue','shared',now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&bot2)
    .bind(&fx.space)
    .bind(&fx.owner)
    .execute(&pool)
    .await
    .expect("rival bot");
    let race_name = format!("race-{suffix}");
    let (first, second) = tokio::join!(
        rakazo_db::bot_mail_send::claim_bot_email_name(&pool, &fx.bot, &race_name),
        rakazo_db::bot_mail_send::claim_bot_email_name(&pool, &bot2, &race_name),
    );
    let outcomes = [first.expect("claim"), second.expect("claim")];
    let claimed = outcomes
        .iter()
        .filter(|o| matches!(o, rakazo_db::bot_mail_send::ClaimOutcome::Claimed))
        .count();
    let taken = outcomes
        .iter()
        .filter(|o| matches!(o, rakazo_db::bot_mail_send::ClaimOutcome::Taken))
        .count();
    assert_eq!((claimed, taken), (1, 1), "{outcomes:?}");
    // Through the tool, the loser hears the taken text.
    let bot2_run = format!("runb2_{suffix}");
    seed_run(&pool, &fx.space, &bot2, &fx.thread_id, &bot2_run, &fx.owner).await;
    let mut rival_knobs = default_knobs(&fx);
    rival_knobs.run_id = Some(bot2_run);
    let (executor2, _ctx, _signal) = make_executor(&pool, &fx, &emu, &bot2, &rival_knobs).await;
    let answer = invoke(
        &executor2,
        "claim_email_address",
        json!({ "name": race_name }),
    )
    .await;
    // Whoever lost the race gets the taken text; the winner repeats fine.
    assert!(
        answer["error"] == "That address isn't available. Ask for another."
            || answer["address"].as_str().is_some(),
        "{answer}"
    );
}
