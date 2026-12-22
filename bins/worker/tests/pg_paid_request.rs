#![allow(clippy::too_many_arguments)]

//! BIL-18 acceptance (tests 1-16): the paid request
//! flow over a fake send and the emulator wallet —
//! the 402 ask, validation texts, approval spending
//! (claim once, fail notes), secret hiding, the
//! sealed effect form and the approved replay.

use std::collections::{BTreeSet, HashSet, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::PgPool;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};

use rakazo_adapters::safe_http::{SafeHttpError, SafeHttpRequest, SafeHttpResponse};
use rakazo_adapters::types::AbortSignal;
use rakazo_core::payment_wallet::WalletProvider;
use rakazo_db::payment_wallets::{PaymentWalletService, WalletActor};
use rakazo_db::purchases::paid_request::{
    hide_secrets, paid_request_effect, request_digest, restore_paid_request,
};
use rakazo_db::purchases::{PurchaseRun, PurchaseService};
use rakazo_db::queue::PgJobQueue;
use rakazo_db::secrets::SecretStore;
use rakazo_worker::run_tools::context::{
    RunLease, RunScope, RunSource, RunToolContext, RunToolScope, ToolDeps,
};
use rakazo_worker::run_tools::purchases;
use rakazo_worker::run_tools::registry::{Registry, ToolRegistrar};
use rakazo_worker::run_tools::replay::{ApprovedReplay, ApprovedReplays, apply_approved_replay};
use rakazo_worker::run_tools::reply::{PreparedCall, ToolCall};

const KEY: &str = "bil18-test-encryption-key-0123456789";
const REASON: &str = "Paying the test API for the data it returned, because the bot needs it for the user's report. This text is long enough to pass the hundred character minimum.";

fn test_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test")
}

async fn with_database<F, Fut>(exercise: F)
where
    F: FnOnce(PgPool) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let options: PgConnectOptions = test_url().parse().expect("parse TEST_DATABASE_URL");
    let admin = PgPoolOptions::new()
        .connect_with(options.clone())
        .await
        .unwrap();
    let dbname: String =
        sqlx::query_scalar("SELECT 'paid_req_' || replace(gen_random_uuid()::text, '-', '')")
            .fetch_one(&admin)
            .await
            .unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE \"{dbname}\"")))
        .execute(&admin)
        .await
        .unwrap();
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .connect_lazy_with(options.database(&dbname).options([("TimeZone", "UTC")]));
    let check = tokio::spawn({
        let pool = pool.clone();
        async move {
            rakazo_db::migrate_all(&pool).await.unwrap();
            PgJobQueue::new(pool.clone()).migrate().await.unwrap();
            rakazo_db::public_tasks::ensure_run_schema(&pool)
                .await
                .unwrap();
            exercise(pool).await;
        }
    })
    .await;
    pool.close().await;
    sqlx::query(
        "SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
         WHERE datname = $1 AND pid <> pg_backend_pid()",
    )
    .bind(&dbname)
    .execute(&admin)
    .await
    .unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP DATABASE \"{dbname}\"")))
        .execute(&admin)
        .await
        .unwrap();
    check.unwrap();
}

fn nonce() -> String {
    format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| (d.as_nanos() % 1_000_000_000) as u64)
            .unwrap_or(0)
    )
}

fn set_env() {
    unsafe {
        std::env::set_var("PAYMENT_WALLET_PROVIDER", "emulator");
        std::env::set_var("ENCRYPTION_KEY", KEY);
    }
}

struct Fx {
    org: String,
    user: String,
    space: String,
    bot: String,
    thread: String,
    run_id: String,
    attempt_id: String,
}

async fn seed(pool: &PgPool, tag: &str) -> Fx {
    let n = nonce();
    let fx = Fx {
        org: format!("org_{tag}_{n}"),
        user: format!("u_{tag}_{n}"),
        space: format!("space_{tag}_{n}"),
        bot: format!("bot_{tag}_{n}"),
        thread: format!("thread_{tag}_{n}"),
        run_id: format!("run_{tag}_{n}"),
        attempt_id: format!("att_{tag}_{n}"),
    };
    sqlx::query(
        r#"INSERT INTO organization (id, name, slug, "createdAt") VALUES ($1, 'Org', $1, now())"#,
    )
    .bind(&fx.org)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO "user" (id, name, email, "emailVerified", timezone, "updatedAt")
           VALUES ($1, 'Buyer', $2, true, 'UTC', now())"#,
    )
    .bind(&fx.user)
    .bind(format!("{}@example.test", fx.user))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO spaces (id, "organizationId", name, "createdAt", "isDefault")
           VALUES ($1, $2, 'Space', now(), false)"#,
    )
    .bind(&fx.space)
    .bind(&fx.org)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO member (id, "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, $3, 'member', now())"#,
    )
    .bind(format!("mem-{}", fx.user))
    .bind(&fx.org)
    .bind(&fx.user)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, $3, $4, 'member', now())"#,
    )
    .bind(format!("sm-{}", fx.user))
    .bind(&fx.space)
    .bind(&fx.org)
    .bind(&fx.user)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "createdAt", "updatedAt")
           VALUES ($1, $2, $3, 'Botty', 'blue', now(), now())"#,
    )
    .bind(&fx.bot)
    .bind(&fx.space)
    .bind(&fx.user)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO threads (id, "spaceId", "userId", "botId", "createdAt")
           VALUES ($1, $2, $3, $4, now())"#,
    )
    .bind(&fx.thread)
    .bind(&fx.space)
    .bind(&fx.user)
    .bind(&fx.bot)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, 'work', 'running', now(), now())"#,
    )
    .bind(format!("task-{}", fx.run_id))
    .bind(&fx.space)
    .bind(&fx.bot)
    .bind(&fx.thread)
    .bind(&fx.user)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId", status, trigger, "leaseOwner", "leaseFence", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, $6, 'running', 'user', 'worker-test', 7, now(), now())"#,
    )
    .bind(&fx.run_id)
    .bind(&fx.space)
    .bind(&fx.bot)
    .bind(&fx.thread)
    .bind(format!("task-{}", fx.run_id))
    .bind(&fx.user)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO attempts (id, "runId", fence, status, "startedAt") VALUES ($1, $2, 7, 'running', now())"#,
    )
    .bind(&fx.attempt_id)
    .bind(&fx.run_id)
    .execute(pool)
    .await
    .unwrap();
    fx
}

async fn connect_wallet(pool: &PgPool, fx: &Fx) {
    let provider: Arc<dyn WalletProvider> =
        Arc::new(rakazo_adapters::payment_wallet::EmulatorWalletProvider::new());
    let wallet = PaymentWalletService::new(
        pool.clone(),
        Arc::new(SecretStore::with_key(KEY.to_owned())),
        Some(provider),
    );
    let actor = WalletActor {
        user_id: fx.user.clone(),
        space_id: fx.space.clone(),
    };
    wallet.connect(&actor).await.expect("connect wallet");
    sqlx::query(r#"UPDATE payment_wallets SET "nextPollAt" = now() - interval '1 second' WHERE "userId" = $1"#)
        .bind(&fx.user)
        .execute(pool)
        .await
        .unwrap();
    wallet.status(&actor).await.expect("wallet status");
}

fn scope(fx: &Fx) -> RunToolScope {
    RunToolScope {
        run: RunScope {
            run_id: fx.run_id.clone(),
            task_id: Some(format!("task-{}", fx.run_id)),
            attempt_id: Some(fx.attempt_id.clone()),
            space_id: fx.space.clone(),
            organization_id: fx.org.clone(),
            bot_id: fx.bot.clone(),
            bot_name: "Botty".to_owned(),
            bot_owner_id: fx.user.clone(),
            user_id: fx.user.clone(),
            thread_id: fx.thread.clone(),
            group_id: None,
            private_member_id: Some(fx.user.clone()),
            trigger: "user".to_owned(),
            routine_id: None,
            source_message_id: None,
            client_nonce: None,
            timezone: None,
        },
        source: RunSource::PrivateChat,
        lease: Some(RunLease {
            owner: "worker-test".to_owned(),
            fence: 7,
            copy_fence: 1,
        }),
        disabled_tools: HashSet::new(),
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
        payment_wallet_connected: true,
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
        email_inbox: false,
        email_send: false,
        email_claim: false,
    }
}

fn run_of(fx: &Fx) -> PurchaseRun {
    PurchaseRun {
        space_id: fx.space.clone(),
        user_id: fx.user.clone(),
        bot_id: fx.bot.clone(),
        thread_id: fx.thread.clone(),
    }
}

fn db_service(pool: &PgPool) -> PurchaseService {
    PurchaseService::new(
        pool.clone(),
        Arc::new(SecretStore::with_key(KEY.to_owned())),
        Some(Arc::new(
            rakazo_adapters::payment_wallet::EmulatorWalletProvider::new(),
        )),
        Arc::new(PgJobQueue::new(pool.clone())),
        None,
    )
}

/// A lazy pool that is never connected (parse-only tests).
fn lazy_pool() -> PgPool {
    let options: PgConnectOptions = test_url().parse().expect("parse TEST_DATABASE_URL");
    PgPoolOptions::new().connect_lazy_with(options)
}

struct Recorded {
    url: String,
    method: String,
    headers: Vec<(String, String)>,
    body: Option<Vec<u8>>,
}

impl Recorded {
    fn of(url: &str, request: &SafeHttpRequest) -> Self {
        Self {
            url: url.to_owned(),
            method: request.method.as_str().to_owned(),
            headers: request
                .headers
                .iter()
                .map(|(name, value)| {
                    (
                        name.as_str().to_owned(),
                        value.to_str().unwrap_or_default().to_owned(),
                    )
                })
                .collect(),
            body: request.body.clone(),
        }
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

type SendResult = Result<SafeHttpResponse, SafeHttpError>;
type SendFut = Pin<Box<dyn Future<Output = SendResult> + Send>>;

fn fake_send(
    script: Vec<SendResult>,
) -> (
    impl Fn(String, SafeHttpRequest) -> SendFut + Send + Sync,
    Arc<Mutex<Vec<Recorded>>>,
) {
    let queue = Arc::new(Mutex::new(VecDeque::from(script)));
    let sent = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&sent);
    let send = move |url: String, request: SafeHttpRequest| -> SendFut {
        let queue = Arc::clone(&queue);
        let recorded = Arc::clone(&recorded);
        Box::pin(async move {
            recorded.lock().unwrap().push(Recorded::of(&url, &request));
            queue
                .lock()
                .unwrap()
                .pop_front()
                .expect("fake send script exhausted")
        })
    };
    (send, sent)
}

fn resp(status: u16, headers: &[(&str, &str)], body: &str) -> SendResult {
    Ok(SafeHttpResponse {
        status: StatusCode::from_u16(status).unwrap(),
        content_type: headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case("content-type"))
            .map(|(_, v)| (*v).to_owned()),
        headers: headers
            .iter()
            .map(|(n, v)| (n.to_lowercase(), (*v).to_owned()))
            .collect(),
        body: body.as_bytes().to_vec(),
        truncated: false,
    })
}

fn challenge(amount: i64, currency: &str) -> String {
    format!("MppTest amount={amount} currency={currency}")
}

fn ask_402(amount: i64, currency: &str) -> SendResult {
    resp(
        402,
        &[("www-authenticate", &challenge(amount, currency))],
        "payment required",
    )
}

fn new_args() -> Value {
    json!({
        "url": "https://api.example.test/items",
        "method": "POST",
        "headers": { "x-api-version": "1" },
        "body": "{\"q\":1}",
        "reason": REASON
    })
}

async fn purchase_count(pool: &PgPool, fx: &Fx) -> i64 {
    sqlx::query_scalar(r#"SELECT count(*) FROM purchases WHERE "userId" = $1"#)
        .bind(&fx.user)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn purchase_status(pool: &PgPool, id: &str) -> String {
    sqlx::query_scalar("SELECT status FROM purchases WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Drive the new-request flow up to a pending purchase.
async fn create_pending(
    service: &PurchaseService,
    fx: &Fx,
    opkey: &str,
    amount: i64,
    currency: &str,
) -> String {
    let (send, _sent) = fake_send(vec![ask_402(amount, currency)]);
    let outcome = service
        .execute_paid_request(&run_of(fx), opkey, &new_args(), send)
        .await
        .expect("execute");
    assert_eq!(
        outcome.result["status"], "pending_approval",
        "{:?}",
        outcome.result
    );
    outcome.result["id"].as_str().expect("id").to_owned()
}

// Test 1: a 402 ask creates a pending purchase and
// seals the request; nothing is paid yet.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn ask_402_creates_pending_purchase() {
    let _url = test_url();
    set_env();
    with_database(|pool| async move {
        let fx = seed(&pool, "ask").await;
        connect_wallet(&pool, &fx).await;
        let service = db_service(&pool);
        let (send, sent) = fake_send(vec![ask_402(250, "usd")]);
        let outcome = service
            .execute_paid_request(&run_of(&fx), "op-ask", &new_args(), send)
            .await
            .expect("execute");
        let result = &outcome.result;
        assert_eq!(result["status"], "pending_approval", "{result}");
        assert_eq!(result["amount"], 250, "{result}");
        assert_eq!(result["currency"], "usd", "{result}");
        let id = result["id"].as_str().expect("id").to_owned();

        {
            let sent = sent.lock().unwrap();
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0].method, "POST");
            assert_eq!(sent[0].header("x-api-version"), Some("1"));
            assert_eq!(sent[0].body.as_deref(), Some(b"{\"q\":1}".as_slice()));
            assert_eq!(sent[0].header("authorization"), None, "no payment sent yet");
        }

        let (sealed, asked): (Option<String>, Option<String>) = sqlx::query_as(
            r#"SELECT "requestCiphertext", "paymentChallenge" FROM purchases WHERE id = $1"#,
        )
        .bind(&id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(sealed.is_some(), "request sealed before asking");
        assert_eq!(asked.as_deref(), Some(challenge(250, "usd").as_str()));
    })
    .await;
}

// Test 2: a non-402 answer comes back verbatim and
// creates no purchase.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn non_402_returned_verbatim() {
    let _url = test_url();
    set_env();
    with_database(|pool| async move {
        let fx = seed(&pool, "free").await;
        connect_wallet(&pool, &fx).await;
        let service = db_service(&pool);
        let (send, _sent) = fake_send(vec![resp(
            200,
            &[("content-type", "application/json")],
            "{\"hello\":1}",
        )]);
        let outcome = service
            .execute_paid_request(&run_of(&fx), "op-free", &new_args(), send)
            .await
            .expect("execute");
        let result = &outcome.result;
        assert_eq!(result["status"], 200, "{result}");
        assert_eq!(result["body"], "{\"hello\":1}", "{result}");
        assert_eq!(result["contentType"], "application/json", "{result}");
        assert!(result.get("error").is_none(), "{result}");
        assert_eq!(purchase_count(&pool, &fx).await, 0);
    })
    .await;
}

// Test 3: an unreadable challenge errors with the
// response attached; a bare 402 passes through.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn unreadable_challenge() {
    let _url = test_url();
    set_env();
    with_database(|pool| async move {
        let fx = seed(&pool, "badask").await;
        connect_wallet(&pool, &fx).await;
        let service = db_service(&pool);
        let (send, _sent) = fake_send(vec![resp(
            402,
            &[("www-authenticate", "Bearer realm=x")],
            "pay",
        )]);
        let outcome = service
            .execute_paid_request(&run_of(&fx), "op-badask", &new_args(), send)
            .await
            .expect("execute");
        let result = &outcome.result;
        assert_eq!(
            result["error"], "The user's wallet can't pay what this request asks for.",
            "{result}"
        );
        assert_eq!(result["status"], 402, "{result}");
        assert_eq!(result["body"], "pay", "{result}");

        let (send, _sent) = fake_send(vec![resp(402, &[], "pay up")]);
        let outcome = service
            .execute_paid_request(&run_of(&fx), "op-bare402", &new_args(), send)
            .await
            .expect("execute");
        let result = &outcome.result;
        assert!(result.get("error").is_none(), "{result}");
        assert_eq!(result["status"], 402, "{result}");
        assert_eq!(result["body"], "pay up", "{result}");
        assert_eq!(purchase_count(&pool, &fx).await, 0);
    })
    .await;
}

// Test 4: invalid input answers with the validation
// text and never sends.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn invalid_args_texts() {
    let _url = test_url();
    set_env();
    let service = db_service(&lazy_pool());
    let run = PurchaseRun {
        space_id: "s".to_owned(),
        user_id: "u".to_owned(),
        bot_id: "b".to_owned(),
        thread_id: "t".to_owned(),
    };
    let good = new_args();
    let cases: Vec<(Value, &str)> = vec![
        (
            {
                let mut v = good.clone();
                v["url"] = json!("http://api.example.test/items");
                v
            },
            "url: Use an HTTPS URL",
        ),
        (
            {
                let mut v = good.clone();
                v["headers"] = json!({ "Authorization": "Bearer x" });
                v
            },
            "Credentials, cookies and connection headers can't be sent",
        ),
        (
            {
                let mut v = good.clone();
                v["method"] = json!("GET");
                v
            },
            "body: A GET request has no body",
        ),
        (
            {
                let mut v = good.clone();
                v["reason"] = json!("too short");
                v
            },
            "reason: String must contain at least 100 character(s)",
        ),
        (
            json!({ "purchase": "p1", "url": "https://api.example.test/items" }),
            "Unrecognized key(s) in object",
        ),
        (
            {
                let mut v = good.clone();
                v["method"] = json!("TRACE");
                v
            },
            "Invalid enum value",
        ),
    ];
    for (args, needle) in cases {
        let (send, sent) = fake_send(vec![]);
        let outcome = service
            .execute_paid_request(&run, "op-invalid", &args, send)
            .await
            .expect("execute");
        let text = outcome.result["error"].as_str().unwrap_or_default();
        assert!(text.contains(needle), "{args}: {text}");
        assert_eq!(sent.lock().unwrap().len(), 0, "{args} was sent");
    }
}

// Test 5: an ask above the payment cap is refused
// before any purchase exists.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn amount_over_max_refused() {
    let _url = test_url();
    set_env();
    with_database(|pool| async move {
        let fx = seed(&pool, "big").await;
        connect_wallet(&pool, &fx).await;
        let service = db_service(&pool);
        let (send, _sent) = fake_send(vec![ask_402(100_000_001, "usd")]);
        let outcome = service
            .execute_paid_request(&run_of(&fx), "op-big", &new_args(), send)
            .await
            .expect("execute");
        let result = &outcome.result;
        assert_eq!(
            result["error"], "The user's wallet can't pay what this request asks for.",
            "{result}"
        );
        assert_eq!(result["status"], 402, "{result}");
        assert_eq!(purchase_count(&pool, &fx).await, 0);
    })
    .await;
}

// Test 6: the server's second ask must match the
// approved amount and currency; a mismatch is
// rejected before the claim.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn currency_mismatch_at_authorize() {
    let _url = test_url();
    set_env();
    with_database(|pool| async move {
        let fx = seed(&pool, "mismatch").await;
        connect_wallet(&pool, &fx).await;
        let service = db_service(&pool);
        let id = create_pending(&service, &fx, "op-mismatch", 250, "usd").await;
        let (send, _sent) = fake_send(vec![ask_402(250, "eur")]);
        let outcome = service
            .execute_paid_request(
                &run_of(&fx),
                "op-pay-mismatch",
                &json!({ "purchase": id }),
                send,
            )
            .await
            .expect("execute");
        let result = &outcome.result;
        assert_eq!(
            result["error"], "The amount must match the payment request.",
            "{result}"
        );
        assert_eq!(purchase_status(&pool, &id).await, "approved", "not claimed");
    })
    .await;
}

// Test 7: the wallet refusing the purchase is
// recorded and nothing is sent.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn wallet_denial_recorded() {
    let _url = test_url();
    set_env();
    with_database(|pool| async move {
        let fx = seed(&pool, "denied").await;
        connect_wallet(&pool, &fx).await;
        let service = db_service(&pool);
        // Above the emulator's deny line, below the cap.
        let id = create_pending(&service, &fx, "op-denied", 150_000, "usd").await;
        let (send, sent) = fake_send(vec![]);
        let outcome = service
            .execute_paid_request(
                &run_of(&fx),
                "op-pay-denied",
                &json!({ "purchase": id }),
                send,
            )
            .await
            .expect("execute");
        let result = &outcome.result;
        assert_eq!(result["status"], "denied", "{result}");
        assert!(
            result["next"]
                .as_str()
                .unwrap_or_default()
                .contains("declined"),
            "{result}"
        );
        assert_eq!(purchase_status(&pool, &id).await, "denied");
        assert_eq!(sent.lock().unwrap().len(), 0, "nothing sent");
    })
    .await;
}

// Test 8: a paid send that times out keeps the
// purchase completed (the payment may have gone
// through, so it still counts).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn paid_send_timeout_keeps_completed() {
    let _url = test_url();
    set_env();
    with_database(|pool| async move {
        let fx = seed(&pool, "timeout").await;
        connect_wallet(&pool, &fx).await;
        let service = db_service(&pool);
        let id = create_pending(&service, &fx, "op-timeout", 250, "usd").await;
        let (send, _sent) = fake_send(vec![
            ask_402(250, "usd"),
            Err(SafeHttpError::DeadlineElapsed),
        ]);
        let outcome = service
            .execute_paid_request(
                &run_of(&fx),
                "op-pay-timeout",
                &json!({ "purchase": id.clone() }),
                send,
            )
            .await
            .expect("execute");
        let result = &outcome.result;
        assert_eq!(result["id"], id, "{result}");
        assert_eq!(result["status"], "completed", "{result}");
        assert!(
            result["error"]
                .as_str()
                .unwrap_or_default()
                .contains("did not finish"),
            "{result}"
        );
        assert_eq!(purchase_status(&pool, &id).await, "completed");
    })
    .await;
}

// Tests 10+11: the purchase path pays once; a second
// call with the same id is already-used.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn purchase_path_completes_once() {
    let _url = test_url();
    set_env();
    with_database(|pool| async move {
        let fx = seed(&pool, "pay").await;
        connect_wallet(&pool, &fx).await;
        let service = db_service(&pool);
        let id = create_pending(&service, &fx, "op-pay", 250, "usd").await;
        let (send, sent) = fake_send(vec![
            ask_402(250, "usd"),
            resp(
                200,
                &[("content-type", "application/json")],
                "{\"done\":true}",
            ),
        ]);
        let outcome = service
            .execute_paid_request(
                &run_of(&fx),
                "op-pay-run",
                &json!({ "purchase": id.clone() }),
                send,
            )
            .await
            .expect("execute");
        let result = &outcome.result;
        assert_eq!(result["purchase"]["id"], id, "{result}");
        assert_eq!(result["purchase"]["status"], "completed", "{result}");
        assert_eq!(result["status"], 200, "{result}");
        assert_eq!(result["body"], "{\"done\":true}", "{result}");
        assert_eq!(purchase_status(&pool, &id).await, "completed");

        {
            let sent = sent.lock().unwrap();
            assert_eq!(sent.len(), 2);
            let proof = sent[1].header("authorization").expect("proof sent");
            assert!(proof.starts_with("MppTest proof="), "{proof}");
            assert!(!outcome.redactions.is_empty());
        }

        let (send, sent) = fake_send(vec![]);
        let outcome = service
            .execute_paid_request(
                &run_of(&fx),
                "op-pay-again",
                &json!({ "purchase": id }),
                send,
            )
            .await
            .expect("execute");
        let text = outcome.result["error"].as_str().unwrap_or_default();
        assert!(text.contains("already used"), "{text}");
        assert_eq!(sent.lock().unwrap().len(), 0, "second spend never sends");
    })
    .await;
}

// Tests 12+13: a second 402, or any non-2xx after
// paying, fails the purchase with the spent note.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn paid_non_2xx_fails_with_note() {
    let _url = test_url();
    set_env();
    with_database(|pool| async move {
        let fx = seed(&pool, "fail").await;
        connect_wallet(&pool, &fx).await;
        let service = db_service(&pool);

        let id_a = create_pending(&service, &fx, "op-fail-a", 250, "usd").await;
        let (send, _sent) = fake_send(vec![ask_402(250, "usd"), ask_402(250, "usd")]);
        let outcome = service
            .execute_paid_request(
                &run_of(&fx),
                "op-pay-a",
                &json!({ "purchase": id_a.clone() }),
                send,
            )
            .await
            .expect("execute");
        let result = &outcome.result;
        assert_eq!(result["purchase"]["status"], "failed", "{result}");
        assert_eq!(result["status"], 402, "{result}");
        assert!(
            result["note"]
                .as_str()
                .unwrap_or_default()
                .contains("payment token is spent"),
            "{result}"
        );
        assert_eq!(purchase_status(&pool, &id_a).await, "failed");

        let id_b = create_pending(&service, &fx, "op-fail-b", 250, "usd").await;
        let (send, _sent) = fake_send(vec![ask_402(250, "usd"), resp(500, &[], "boom")]);
        let outcome = service
            .execute_paid_request(
                &run_of(&fx),
                "op-pay-b",
                &json!({ "purchase": id_b.clone() }),
                send,
            )
            .await
            .expect("execute");
        let result = &outcome.result;
        assert_eq!(result["purchase"]["status"], "failed", "{result}");
        assert_eq!(result["status"], 500, "{result}");
        assert_eq!(result["body"], "boom", "{result}");
        assert!(
            result["note"]
                .as_str()
                .unwrap_or_default()
                .contains("payment token is spent"),
            "{result}"
        );
        assert_eq!(purchase_status(&pool, &id_b).await, "failed");
    })
    .await;
}

// Test 14: payment secrets never reach the model —
// replaced whole, cut at the char limit, and a
// truncated tail loses a secret's prefix too.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn response_secrets_hidden() {
    let _url = test_url();
    set_env();
    with_database(|pool| async move {
        let fx = seed(&pool, "hidden").await;
        connect_wallet(&pool, &fx).await;
        let service = db_service(&pool);
        let proof = format!("MppTest proof={}", challenge(250, "usd"));

        let id = create_pending(&service, &fx, "op-hidden", 250, "usd").await;
        let (send, _sent) = fake_send(vec![
            ask_402(250, "usd"),
            resp(200, &[], &format!("echo {proof} end")),
        ]);
        let outcome = service
            .execute_paid_request(
                &run_of(&fx),
                "op-pay-hidden",
                &json!({ "purchase": id }),
                send,
            )
            .await
            .expect("execute");
        let body = outcome.result["body"].as_str().expect("body").to_owned();
        assert!(body.contains("[redacted]"), "{body}");
        assert!(!body.contains("proof=MppTest"), "{body}");

        // Long body: cut at 50,000 chars, flagged.
        let id = create_pending(&service, &fx, "op-long", 250, "usd").await;
        let mut big = resp(200, &[], &"x".repeat(60_000));
        if let Ok(response) = &mut big {
            response.truncated = true;
        }
        let (send, _sent) = fake_send(vec![ask_402(250, "usd"), big]);
        let outcome = service
            .execute_paid_request(
                &run_of(&fx),
                "op-pay-long",
                &json!({ "purchase": id }),
                send,
            )
            .await
            .expect("execute");
        let body = outcome.result["body"].as_str().expect("body");
        assert_eq!(body.chars().count(), 50_000);
        assert_eq!(outcome.result["truncated"], true);
    })
    .await;
}

// Test 9: an approved replay restores the live
// headers and body into the sealed approved form;
// changed live input is refused.
async fn replay_once(
    pool: &PgPool,
    fx: &Fx,
    approved: Value,
    live: Value,
) -> (Value, Option<String>, Option<String>) {
    let deps = ToolDeps::from_pool(pool.clone(), None);
    let mut registrar = ToolRegistrar::default();
    purchases::register(&mut registrar, &deps);
    let ctx = Arc::new(RunToolContext::new(
        deps,
        scope(fx),
        AbortSignal::new(),
        BTreeSet::new(),
    ));
    let registry = Registry::build(registrar, Arc::clone(&ctx))
        .await
        .expect("registry");
    let spec = registry.spec("paid_request").expect("paid_request spec");
    ctx.set_approved_replays(ApprovedReplays::new(vec![ApprovedReplay {
        kind: "paid_request".to_owned(),
        request: approved,
        idempotency_key: "key-1".to_owned(),
    }]));
    let call = ToolCall {
        name: "paid_request".to_owned(),
        args: live,
        execution_id: "exec-1".to_owned(),
        effect_id: None,
        effect_key: "effect-1".to_owned(),
        observer: None,
        previously_started: false,
    };
    let mut prepared = PreparedCall::from_call(&call);
    let outcome = apply_approved_replay(&ctx, spec, &mut prepared);
    (
        prepared.args.clone(),
        prepared.approved_key.clone(),
        outcome.map(|o| o.value["error"].as_str().unwrap_or_default().to_owned()),
    )
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn approved_replay_restores_sealed_request() {
    let _url = test_url();
    set_env();
    with_database(|pool| async move {
        let fx = seed(&pool, "replay").await;
        let live = new_args();
        let approved = paid_request_effect(&live);

        let (args, key, error) = replay_once(&pool, &fx, approved.clone(), live.clone()).await;
        assert!(error.is_none(), "{error:?}");
        assert_eq!(key.as_deref(), Some("key-1"));
        assert_eq!(args, live, "live headers and body restored, seal gone");

        let mut changed = live.clone();
        changed["body"] = json!("{\"q\":2}");
        let (_args, _key, error) = replay_once(&pool, &fx, approved, changed).await;
        let text = error.expect("mismatch refused");
        assert!(
            text.contains("The request changed after approval"),
            "{text}"
        );
    })
    .await;
}

// Test 15: the effect form keeps only the digest;
// restore round-trips and rejects changes. A cut
// body loses a secret's prefix at the tail.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn effect_form_seals_digest() {
    let _url = test_url();
    let live = new_args();
    let effect = paid_request_effect(&live);
    assert!(effect.get("headers").is_none(), "{effect}");
    assert!(effect.get("body").is_none(), "{effect}");
    assert_eq!(effect["url"], live["url"], "{effect}");
    assert_eq!(effect["method"], live["method"], "{effect}");
    assert_eq!(
        effect["sealed"],
        request_digest(live.get("headers"), live.get("body")),
        "{effect}"
    );

    let restored = restore_paid_request(&effect, &live).expect("restore");
    assert_eq!(restored, live);

    let mut changed = live.clone();
    changed["headers"]["x-api-version"] = json!("2");
    let error = restore_paid_request(&effect, &changed).expect_err("changed refused");
    assert!(error.contains("request changed"), "{error}");

    let proof = format!("MppTest proof={}", challenge(250, "usd"));
    let tail = format!("{}{}", "y".repeat(10), &proof[..12]);
    assert_eq!(hide_secrets(&tail, &[proof], true), "y".repeat(10));
}

// Test 16: the sealed request goes out verbatim on
// both sends; the paid send only adds the proof.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn stored_request_sent_verbatim() {
    let _url = test_url();
    set_env();
    with_database(|pool| async move {
        let fx = seed(&pool, "verbatim").await;
        connect_wallet(&pool, &fx).await;
        let service = db_service(&pool);
        let args = json!({
            "url": "https://api.example.test/items",
            "method": "POST",
            "headers": { "x-api-version": "1", "x-trace": "abc" },
            "body": "payload",
            "reason": REASON
        });
        let (send, _sent) = fake_send(vec![ask_402(250, "usd")]);
        let outcome = service
            .execute_paid_request(&run_of(&fx), "op-verbatim", &args, send)
            .await
            .expect("execute");
        let id = outcome.result["id"].as_str().expect("id").to_owned();

        let (send, sent) = fake_send(vec![ask_402(250, "usd"), resp(200, &[], "ok")]);
        let outcome = service
            .execute_paid_request(
                &run_of(&fx),
                "op-pay-verbatim",
                &json!({ "purchase": id }),
                send,
            )
            .await
            .expect("execute");
        assert_eq!(
            outcome.result["purchase"]["status"], "completed",
            "{:?}",
            outcome.result
        );

        let sent = sent.lock().unwrap();
        assert_eq!(sent.len(), 2);
        for (index, paid) in [(0, false), (1, true)] {
            let request = &sent[index];
            assert_eq!(request.url, "https://api.example.test/items");
            assert_eq!(request.method, "POST");
            assert_eq!(request.header("x-api-version"), Some("1"));
            assert_eq!(request.header("x-trace"), Some("abc"));
            assert_eq!(request.body.as_deref(), Some(b"payload".as_slice()));
            match request.header("authorization") {
                Some(proof) => {
                    assert!(paid, "first send carries no proof");
                    assert!(proof.starts_with("MppTest proof="), "{proof}");
                }
                None => assert!(!paid, "paid send carries the proof"),
            }
        }
    })
    .await;
}
