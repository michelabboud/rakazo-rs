#![allow(clippy::too_many_arguments)]

//! BIL-17 acceptance (storage half): request, count,
//! wallet ask, row, poll, settle, wake, fills and
//! redactions over Postgres with the emulator wallet
//! and a scripted fake. Gated like the other `pg_*`
//! suites.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use chrono::{Duration, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};

use rakazo_adapters::payment_wallet::EmulatorWalletProvider;
use rakazo_core::payment_wallet::{
    BillingAddress, CardSecret, CardSummary, ConnectResult, ConnectStart, HttpPaymentAuthorization,
    HttpPaymentChallenge, PurchaseCredentialKind, PurchaseRequest, PurchaseSnapshot,
    PurchaseStatus, WalletCredential, WalletError, WalletFuture, WalletProvider,
};
use rakazo_db::billing::spending::save_spending_limit;
use rakazo_db::payment_wallets::{PaymentWalletService, WalletActor};
use rakazo_db::purchases::{PurchaseRun, PurchaseService};
use rakazo_db::queue::PgJobQueue;
use rakazo_db::secrets::SecretStore;
use rakazo_contracts::billing::{SpendingCurrency, SpendingLimit, SpendingPeriod};

const KEY: &str = "bil17-test-encryption-key-0123456789";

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
    let admin = PgPoolOptions::new().connect_with(options.clone()).await.unwrap();
    let dbname: String =
        sqlx::query_scalar("SELECT 'purchases_' || replace(gen_random_uuid()::text, '-', '')")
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

struct Fx {
    user: String,
    space: String,
    bot: String,
    thread: String,
}

async fn seed_fx(pool: &PgPool, tag: &str) -> Fx {
    let n = nonce();
    let fx = Fx {
        user: format!("u_{tag}_{n}"),
        space: format!("space_{tag}_{n}"),
        bot: format!("bot_{tag}_{n}"),
        thread: format!("thread_{tag}_{n}"),
    };
    sqlx::query(
        r#"INSERT INTO organization (id, name, slug, "createdAt")
           VALUES ('org-purchases', 'Org', 'org-purchases', now()) ON CONFLICT (id) DO NOTHING"#,
    )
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
           VALUES ($1, 'org-purchases', 'Space', now(), false)"#,
    )
    .bind(&fx.space)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO member (id, "organizationId", "userId", role, "createdAt")
           VALUES ($1, 'org-purchases', $2, 'member', now())"#,
    )
    .bind(format!("mem-{}", fx.user))
    .bind(&fx.user)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, 'org-purchases', $3, 'member', now())"#,
    )
    .bind(format!("sm-{}", fx.user))
    .bind(&fx.space)
    .bind(&fx.user)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "createdAt", "updatedAt")
           VALUES ($1, $2, $3, 'Buyer Bot', 'blue', now(), now())"#,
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
    fx
}

fn run(fx: &Fx) -> PurchaseRun {
    PurchaseRun {
        space_id: fx.space.clone(),
        user_id: fx.user.clone(),
        bot_id: fx.bot.clone(),
        thread_id: fx.thread.clone(),
    }
}

fn actor(fx: &Fx) -> WalletActor {
    WalletActor {
        user_id: fx.user.clone(),
        space_id: fx.space.clone(),
    }
}

fn secrets() -> Arc<SecretStore> {
    Arc::new(SecretStore::with_key(KEY.to_owned()))
}

/// Connect the emulator wallet for this user.
async fn connect_wallet(pool: &PgPool, fx: &Fx, provider: Arc<dyn WalletProvider>) {
    let wallet = PaymentWalletService::new(pool.clone(), secrets(), Some(provider));
    wallet.connect(&actor(fx)).await.expect("wallet connect");
    sqlx::query(r#"UPDATE payment_wallets SET "nextPollAt" = now() - interval '1 second' WHERE "userId" = $1"#)
        .bind(&fx.user)
        .execute(pool)
        .await
        .unwrap();
    let status = wallet.status(&actor(fx)).await.expect("wallet status");
    assert!(matches!(
        status,
        rakazo_contracts::billing::PaymentWalletStatus::Connected { .. }
    ));
}

fn purchase_service(
    pool: &PgPool,
    provider: Option<Arc<dyn WalletProvider>>,
) -> PurchaseService {
    PurchaseService::new(
        pool.clone(),
        secrets(),
        provider,
        Arc::new(PgJobQueue::new(pool.clone())),
        None,
    )
}

fn request_args(amount: i64) -> Value {
    json!({
        "merchantName": "Shop",
        "merchantUrl": "https://shop.example/checkout",
        "amount": amount,
        "currency": "usd",
        "reason": "x".repeat(120)
    })
}

async fn count(pool: &PgPool, sql: &'static str, bind: &str) -> i64 {
    sqlx::query_scalar(sql)
        .bind(bind)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[derive(Default)]
struct FakeState {
    create_mode: CreateMode,
    create_calls: usize,
    get_statuses: VecDeque<PurchaseStatus>,
    get_calls: usize,
}

#[derive(Clone, Copy, Default, PartialEq)]
enum CreateMode {
    #[default]
    Ok,
    Rejected,
    Disconnected,
    Failed,
}

#[derive(Clone)]
struct FakeProvider {
    state: Arc<Mutex<FakeState>>,
}

impl FakeProvider {
    fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(FakeState::default())),
        }
    }
    fn with_statuses(statuses: Vec<PurchaseStatus>) -> Self {
        let fake = Self::new();
        fake.state.lock().unwrap().get_statuses = statuses.into();
        fake
    }
    fn set_create_mode(&self, mode: CreateMode) {
        self.state.lock().unwrap().create_mode = mode;
    }
    fn create_calls(&self) -> usize {
        self.state.lock().unwrap().create_calls
    }
    fn get_calls(&self) -> usize {
        self.state.lock().unwrap().get_calls
    }
}

const FAKE_CREDENTIALS: &[PurchaseCredentialKind] = &[
    PurchaseCredentialKind::Card,
    PurchaseCredentialKind::PayToken,
];

const FAKE_TOKEN: &str = "emulator_token_fake";

impl WalletProvider for FakeProvider {
    fn id(&self) -> &str {
        "fake"
    }
    fn display_name(&self) -> &str {
        "Fake"
    }
    fn credentials(&self) -> &[PurchaseCredentialKind] {
        FAKE_CREDENTIALS
    }

    fn begin_connect<'a>(&'a self, _client_name: &'a str) -> WalletFuture<'a, ConnectStart> {
        Box::pin(async {
            Ok(ConnectStart {
                state: "fake-state".to_owned(),
                verification_url: "https://wallet.example/connect/1".to_owned(),
                user_code: "FAKE".to_owned(),
                expires_at: Utc::now() + Duration::minutes(15),
                interval_ms: 1000,
            })
        })
    }

    fn poll_connect<'a>(&'a self, _state: &'a str) -> WalletFuture<'a, ConnectResult> {
        Box::pin(async {
            Ok(ConnectResult::Connected {
                credential: WalletCredential {
                    secret: FAKE_TOKEN.to_owned(),
                    refresh_at: Some(Utc::now() + Duration::hours(1)),
                },
            })
        })
    }

    fn refresh<'a>(
        &'a self,
        credential: &'a WalletCredential,
    ) -> WalletFuture<'a, WalletCredential> {
        Box::pin(async move { Ok(credential.clone()) })
    }

    fn disconnect<'a>(&'a self, _credential: &'a WalletCredential) -> WalletFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn create_purchase<'a>(
        &'a self,
        _credential: &'a WalletCredential,
        request: &'a PurchaseRequest,
    ) -> WalletFuture<'a, PurchaseSnapshot> {
        Box::pin(async move {
            let mode = {
                let mut state = self.state.lock().unwrap();
                state.create_calls += 1;
                state.create_mode
            };
            match mode {
                CreateMode::Rejected => Err(WalletError::Rejected(
                    "The wallet turned it down.".to_owned(),
                )),
                CreateMode::Disconnected => Err(WalletError::Disconnected),
                CreateMode::Failed => Err(WalletError::Failed("timeout")),
                CreateMode::Ok => Ok(PurchaseSnapshot {
                    id: format!("fake_purchase_{}", request.idempotency_key),
                    status: PurchaseStatus::PendingApproval,
                    approval_url: Some("https://wallet.example/approve/1".to_owned()),
                    card: None,
                }),
            }
        })
    }

    fn get_purchase<'a>(
        &'a self,
        _credential: &'a WalletCredential,
        id: &'a str,
    ) -> WalletFuture<'a, PurchaseSnapshot> {
        Box::pin(async move {
            let status = {
                let mut state = self.state.lock().unwrap();
                state.get_calls += 1;
                state
                    .get_statuses
                    .pop_front()
                    .unwrap_or(PurchaseStatus::Approved)
            };
            Ok(PurchaseSnapshot {
                id: id.to_owned(),
                status,
                approval_url: None,
                card: (status == PurchaseStatus::Approved).then(|| CardSummary {
                    brand: "visa".to_owned(),
                    last4: "4242".to_owned(),
                    exp_month: 12,
                    exp_year: 2034,
                    billing_address: Some(BillingAddress {
                        name: "Test User".to_owned(),
                        line1: "1 Test Street".to_owned(),
                        line2: None,
                        city: None,
                        state: None,
                        postal_code: None,
                        country: "US".to_owned(),
                    }),
                }),
            })
        })
    }

    fn reveal_card<'a>(
        &'a self,
        _credential: &'a WalletCredential,
        _id: &'a str,
    ) -> WalletFuture<'a, CardSecret> {
        Box::pin(async {
            Ok(CardSecret {
                number: "4242424242424242".to_owned(),
                cvc: Some("123".to_owned()),
            })
        })
    }

    fn reveal_pay_token<'a>(
        &'a self,
        _credential: &'a WalletCredential,
        _id: &'a str,
    ) -> WalletFuture<'a, String> {
        Box::pin(async { Ok("fake_pay_token".to_owned()) })
    }

    fn read_http_payment_challenge<'a>(
        &'a self,
        _www_authenticate: &'a str,
    ) -> WalletFuture<'a, Option<HttpPaymentChallenge>> {
        Box::pin(async { Ok(None) })
    }

    fn authorize_http_payment<'a>(
        &'a self,
        _credential: &'a WalletCredential,
        _id: &'a str,
        _approved: &'a str,
        _www_authenticate: &'a str,
    ) -> WalletFuture<'a, HttpPaymentAuthorization> {
        Box::pin(async { Err(WalletError::Failed("unused")) })
    }
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn request_counts_and_replays_once() {
    let _url = test_url();
    with_database(|pool| async move {
        let fx = seed_fx(&pool, "req").await;
        let emulator: Arc<dyn WalletProvider> = Arc::new(EmulatorWalletProvider::new());
        connect_wallet(&pool, &fx, emulator.clone()).await;
        let svc = purchase_service(&pool, Some(emulator));

        // Test 1: request -> row, one count, one job,
        // answer without the card.
        let answer = svc
            .request_purchase(&run(&fx), "op-req-1", &request_args(500))
            .await
            .expect("request");
        let value = answer.into_value();
        assert_eq!(value["status"], "pending_approval", "{value}");
        assert!(value["approvalUrl"].as_str().is_some(), "{value}");
        assert!(value.get("card").is_none(), "{value}");
        assert_eq!(value["next"], "Tell the user to approve it in their wallet, then end your turn. You are woken when they decide.", "{value}");
        let purchases: i64 = count(&pool, "SELECT COUNT(*) FROM purchases WHERE \"userId\" = $1", &fx.user).await;
        let payments: i64 = count(&pool, "SELECT COUNT(*) FROM payments WHERE \"userId\" = $1 AND \"releasedAt\" IS NULL", &fx.user).await;
        let jobs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM rakazo_jobs WHERE task = 'purchase.poll'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!((purchases, payments, jobs), (1, 1, 1));

        // Test 2: the same effect key from eight
        // connections lands as one row and one count.
        let mut handles = Vec::new();
        for _ in 0..8 {
            let svc = PurchaseService::new(
                pool.clone(),
                secrets(),
                Some(Arc::new(EmulatorWalletProvider::new())),
                Arc::new(PgJobQueue::new(pool.clone())),
                None,
            );
            // The wallet credential is the stored one;
            // each service shares the same pool and
            // wallet row, only the provider instance
            // differs (the emulator is stateless for
            // reads of its own tokens).
            let run = run(&fx);
            handles.push(tokio::spawn(async move {
                svc.request_purchase(&run, "op-req-2", &request_args(700))
                    .await
            }));
        }
        let mut ids = std::collections::HashSet::new();
        for handle in handles {
            let answer = handle.await.unwrap().expect("concurrent request");
            ids.insert(answer.into_value()["id"].as_str().expect("id").to_owned());
        }
        assert_eq!(ids.len(), 1, "one purchase for the shared key");
        let purchases: i64 = count(&pool, "SELECT COUNT(*) FROM purchases WHERE \"userId\" = $1", &fx.user).await;
        let payments: i64 = count(&pool, "SELECT COUNT(*) FROM payments WHERE \"userId\" = $1 AND \"releasedAt\" IS NULL", &fx.user).await;
        assert_eq!((purchases, payments), (2, 2));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn limit_and_wallet_failures() {
    let _url = test_url();
    with_database(|pool| async move {
        // Test 3: limit 100, two requests of 60 at
        // once: the wallet is asked once.
        let fx = seed_fx(&pool, "limit").await;
        let fake = FakeProvider::new();
        connect_wallet(&pool, &fx, Arc::new(fake.clone())).await;
        save_spending_limit(
            &pool,
            &fx.user,
            Some(SpendingLimit {
                amount: 100,
                currency: SpendingCurrency::Usd,
                period: SpendingPeriod::Day,
            }),
        )
        .await
        .unwrap();
        let svc = purchase_service(&pool, Some(Arc::new(fake.clone())));
        let mut handles = Vec::new();
        for key in ["op-limit-a", "op-limit-b"] {
            let svc = PurchaseService::new(
                pool.clone(),
                secrets(),
                Some(Arc::new(fake.clone())),
                Arc::new(PgJobQueue::new(pool.clone())),
                None,
            );
            let run = run(&fx);
            handles.push(tokio::spawn(async move {
                svc.request_purchase(&run, key, &request_args(60)).await
            }));
        }
        let mut views = 0;
        let mut refusals = Vec::new();
        for handle in handles {
            match handle.await.unwrap().expect("request") {
                rakazo_db::purchases::PurchaseAnswer::View(_) => views += 1,
                other => refusals.push(other.into_value()),
            }
        }
        assert_eq!(views, 1);
        assert_eq!(refusals.len(), 1);
        assert!(
            refusals[0]["error"]
                .as_str()
                .unwrap()
                .contains("spending limit of $1.00 a day ($0.60 spent)"),
            "{refusals:?}"
        );
        assert_eq!(fake.create_calls(), 1, "wallet asked once");
        let _ = svc;

        // Test 4: wallet refuses -> count released, no row.
        let fx2 = seed_fx(&pool, "refuse").await;
        let fake2 = FakeProvider::new();
        fake2.set_create_mode(CreateMode::Rejected);
        connect_wallet(&pool, &fx2, Arc::new(fake2.clone())).await;
        let svc2 = purchase_service(&pool, Some(Arc::new(fake2.clone())));
        let answer = svc2
            .request_purchase(&run(&fx2), "op-refused", &request_args(500))
            .await
            .expect("request");
        assert_eq!(answer.into_value()["error"], "The wallet turned it down.");
        let purchases: i64 = count(&pool, "SELECT COUNT(*) FROM purchases WHERE \"userId\" = $1", &fx2.user).await;
        let released: i64 = count(&pool, "SELECT COUNT(*) FROM payments WHERE \"userId\" = $1 AND \"releasedAt\" IS NOT NULL", &fx2.user).await;
        assert_eq!((purchases, released), (0, 1));

        // Disconnected also releases, with its text.
        let fx3 = seed_fx(&pool, "disc").await;
        let fake3 = FakeProvider::new();
        fake3.set_create_mode(CreateMode::Disconnected);
        connect_wallet(&pool, &fx3, Arc::new(fake3.clone())).await;
        let svc3 = purchase_service(&pool, Some(Arc::new(fake3.clone())));
        let answer = svc3
            .request_purchase(&run(&fx3), "op-disc", &request_args(500))
            .await
            .expect("request");
        assert_eq!(
            answer.into_value()["error"],
            "The user's wallet is not connected. Ask them to connect it in Settings, then try again."
        );
        let released: i64 = count(&pool, "SELECT COUNT(*) FROM payments WHERE \"userId\" = $1 AND \"releasedAt\" IS NOT NULL", &fx3.user).await;
        assert_eq!(released, 1);

        // Test 5: wallet times out (failed) -> count
        // stays; the repeat with the same key stores
        // the purchase the wallet made, once.
        let fx4 = seed_fx(&pool, "timeout").await;
        let fake4 = FakeProvider::new();
        fake4.set_create_mode(CreateMode::Failed);
        connect_wallet(&pool, &fx4, Arc::new(fake4.clone())).await;
        let svc4 = purchase_service(&pool, Some(Arc::new(fake4.clone())));
        let failed = svc4
            .request_purchase(&run(&fx4), "op-timeout", &request_args(500))
            .await;
        assert!(failed.is_err(), "timeout is a tool error: {failed:?}");
        let counting: i64 = count(&pool, "SELECT COUNT(*) FROM payments WHERE \"userId\" = $1 AND \"releasedAt\" IS NULL", &fx4.user).await;
        assert_eq!(counting, 1, "count stays after a timeout");
        fake4.set_create_mode(CreateMode::Ok);
        let answer = svc4
            .request_purchase(&run(&fx4), "op-timeout", &request_args(500))
            .await
            .expect("repeat request");
        assert_eq!(answer.into_value()["status"], "pending_approval");
        let purchases: i64 = count(&pool, "SELECT COUNT(*) FROM purchases WHERE \"userId\" = $1", &fx4.user).await;
        let counting: i64 = count(&pool, "SELECT COUNT(*) FROM payments WHERE \"userId\" = $1 AND \"releasedAt\" IS NULL", &fx4.user).await;
        assert_eq!((purchases, counting), (1, 1));
    })
    .await;
}

async fn request_and_approve(_pool: &PgPool, fx: &Fx, svc: &PurchaseService, key: &str) -> String {
    let answer = svc
        .request_purchase(&run(fx), key, &request_args(500))
        .await
        .expect("request");
    let id = answer.into_value()["id"].as_str().expect("id").to_owned();
    svc.poll_purchase(&id).await.expect("poll");
    id
}

async fn wake_runs(pool: &PgPool, space: &str) -> Vec<(String, String)> {
    sqlx::query("SELECT id, status FROM runs WHERE \"spaceId\" = $1 AND trigger = 'purchase'")
        .bind(space)
        .fetch_all(pool)
        .await
        .unwrap()
        .into_iter()
        .map(|row| {
            use sqlx::Row;
            (row.get("id"), row.get("status"))
        })
        .collect()
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn poll_settle_and_wakes() {
    let _url = test_url();
    with_database(|pool| async move {
        // Test 6: the wallet answered but the process
        // died before the row: the repeat stores it.
        let fx = seed_fx(&pool, "crash").await;
        let fake = FakeProvider::new();
        connect_wallet(&pool, &fx, Arc::new(fake.clone())).await;
        let svc = purchase_service(&pool, Some(Arc::new(fake.clone())));
        fake.set_create_mode(CreateMode::Failed);
        let _ = svc.request_purchase(&run(&fx), "op-crash", &request_args(500)).await;
        fake.set_create_mode(CreateMode::Ok);
        let answer = svc
            .request_purchase(&run(&fx), "op-crash", &request_args(500))
            .await
            .expect("repeat");
        assert_eq!(answer.into_value()["status"], "pending_approval");
        let purchases: i64 = count(&pool, "SELECT COUNT(*) FROM purchases WHERE \"userId\" = $1", &fx.user).await;
        assert_eq!(purchases, 1);

        // Test 7: approved by the poll -> one task, one
        // run, one wake job; polling again adds nothing.
        let fx7 = seed_fx(&pool, "poll").await;
        let emulator: Arc<dyn WalletProvider> = Arc::new(EmulatorWalletProvider::new());
        connect_wallet(&pool, &fx7, emulator.clone()).await;
        let svc7 = purchase_service(&pool, Some(emulator));
        let id7 = request_and_approve(&pool, &fx7, &svc7, "op-poll").await;
        let _ = &id7;
        let runs = wake_runs(&pool, &fx7.space).await;
        assert_eq!(runs.len(), 1, "{runs:?}");
        let tasks: i64 = count(&pool, "SELECT COUNT(*) FROM tasks WHERE \"spaceId\" = $1", &fx7.space).await;
        let wake_jobs: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM rakazo_jobs WHERE task = 'run.continue'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(tasks, 1);
        assert!(wake_jobs >= 1);
        svc7.poll_purchase(&id7).await.expect("second poll");
        assert_eq!(wake_runs(&pool, &fx7.space).await.len(), 1);

        // Test 8: poll and purchase_status at once ->
        // at most one wake.
        let fx8 = seed_fx(&pool, "race").await;
        let emulator8: Arc<dyn WalletProvider> = Arc::new(EmulatorWalletProvider::new());
        connect_wallet(&pool, &fx8, emulator8.clone()).await;
        let svc8 = purchase_service(&pool, Some(emulator8));
        let answer = svc8
            .request_purchase(&run(&fx8), "op-race", &request_args(500))
            .await
            .expect("request");
        let id8 = answer.into_value()["id"].as_str().expect("id").to_owned();
        let poll_task = {
            let svc = PurchaseService::new(
                pool.clone(),
                secrets(),
                Some(Arc::new(EmulatorWalletProvider::new())),
                Arc::new(PgJobQueue::new(pool.clone())),
                None,
            );
            let id = id8.clone();
            tokio::spawn(async move { svc.poll_purchase(&id).await })
        };
        let _ = svc8
            .purchase_status(&run(&fx8), &json!({ "id": id8 }))
            .await
            .expect("status");
        poll_task.await.unwrap().expect("poll");
        assert!(wake_runs(&pool, &fx8.space).await.len() <= 1);

        // Test 9: the same poll delivered five times
        // wakes once.
        let fx9 = seed_fx(&pool, "five").await;
        let emulator9: Arc<dyn WalletProvider> = Arc::new(EmulatorWalletProvider::new());
        connect_wallet(&pool, &fx9, emulator9.clone()).await;
        let svc9 = purchase_service(&pool, Some(emulator9));
        let answer = svc9
            .request_purchase(&run(&fx9), "op-five", &request_args(500))
            .await
            .expect("request");
        let id9 = answer.into_value()["id"].as_str().expect("id").to_owned();
        for _ in 0..5 {
            svc9.poll_purchase(&id9).await.expect("poll");
        }
        assert_eq!(wake_runs(&pool, &fx9.space).await.len(), 1);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn status_transitions_and_expiry() {
    let _url = test_url();
    with_database(|pool| async move {
        // Test 10: approved -> needs_action ->
        // approved wakes for approved and needs_action
        // (two runs; the return to approved was
        // already woken).
        let fx = seed_fx(&pool, "seq").await;
        let fake = FakeProvider::with_statuses(vec![
            PurchaseStatus::Approved,
            PurchaseStatus::NeedsAction,
            PurchaseStatus::Approved,
        ]);
        connect_wallet(&pool, &fx, Arc::new(fake.clone())).await;
        let svc = purchase_service(&pool, Some(Arc::new(fake.clone())));
        let answer = svc
            .request_purchase(&run(&fx), "op-seq", &request_args(500))
            .await
            .expect("request");
        let id = answer.into_value()["id"].as_str().expect("id").to_owned();
        svc.poll_purchase(&id).await.expect("poll approved");
        assert_eq!(wake_runs(&pool, &fx.space).await.len(), 1);
        // Back to pending with a needs_action ahead.
        sqlx::query(r#"UPDATE purchases SET status = 'needs_action', "nextPollAt" = now() - interval '1 second' WHERE id = $1"#)
            .bind(&id)
            .execute(&pool)
            .await
            .unwrap();
        svc.poll_purchase(&id).await.expect("poll needs_action");
        assert_eq!(wake_runs(&pool, &fx.space).await.len(), 2);
        sqlx::query(r#"UPDATE purchases SET "nextPollAt" = now() - interval '1 second' WHERE id = $1"#)
            .bind(&id)
            .execute(&pool)
            .await
            .unwrap();
        svc.poll_purchase(&id).await.expect("poll approved again");
        assert_eq!(wake_runs(&pool, &fx.space).await.len(), 2, "approved already woken");

        // Test 11: a stale pending read after approval
        // changes nothing.
        let fx11 = seed_fx(&pool, "stale").await;
        let fake11 = FakeProvider::with_statuses(vec![
            PurchaseStatus::Approved,
            PurchaseStatus::PendingApproval,
        ]);
        connect_wallet(&pool, &fx11, Arc::new(fake11.clone())).await;
        let svc11 = purchase_service(&pool, Some(Arc::new(fake11.clone())));
        let answer = svc11
            .request_purchase(&run(&fx11), "op-stale", &request_args(500))
            .await
            .expect("request");
        let id11 = answer.into_value()["id"].as_str().expect("id").to_owned();
        svc11.poll_purchase(&id11).await.expect("poll");
        let _ = svc11
            .purchase_status(&run(&fx11), &json!({ "id": id11 }))
            .await
            .expect("status");
        let stored: String = sqlx::query_scalar("SELECT status FROM purchases WHERE id = $1")
            .bind(&id11)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(stored, "approved");

        // Test 12: denied releases the count;
        // approved keeps counting.
        let fx12 = seed_fx(&pool, "denied").await;
        let fake12 = FakeProvider::with_statuses(vec![PurchaseStatus::Denied]);
        connect_wallet(&pool, &fx12, Arc::new(fake12.clone())).await;
        let svc12 = purchase_service(&pool, Some(Arc::new(fake12.clone())));
        let answer = svc12
            .request_purchase(&run(&fx12), "op-denied", &request_args(500))
            .await
            .expect("request");
        let id12 = answer.into_value()["id"].as_str().expect("id").to_owned();
        svc12.poll_purchase(&id12).await.expect("poll denied");
        let released: i64 = count(&pool, "SELECT COUNT(*) FROM payments WHERE \"operationKey\" = 'op-denied' AND \"releasedAt\" IS NOT NULL", "op-denied").await;
        assert_eq!(released, 1);
        svc12.poll_purchase(&id12).await.expect("poll again");
        let rows: i64 = count(&pool, "SELECT COUNT(*) FROM payments WHERE \"operationKey\" = 'op-denied'", "op-denied").await;
        assert_eq!(rows, 1, "released once");

        let fx12b = seed_fx(&pool, "keeps").await;
        let emulator12: Arc<dyn WalletProvider> = Arc::new(EmulatorWalletProvider::new());
        connect_wallet(&pool, &fx12b, emulator12.clone()).await;
        let svc12b = purchase_service(&pool, Some(emulator12));
        let answer = svc12b
            .request_purchase(&run(&fx12b), "op-keeps", &request_args(500))
            .await
            .expect("request");
        let id12b = answer.into_value()["id"].as_str().expect("id").to_owned();
        svc12b.poll_purchase(&id12b).await.expect("poll approved");
        let counting: i64 = count(&pool, "SELECT COUNT(*) FROM payments WHERE \"operationKey\" = 'op-keeps' AND \"releasedAt\" IS NULL", "op-keeps").await;
        assert_eq!(counting, 1);

        // Test 14: after 35 minutes the poll expires
        // the purchase without asking the wallet.
        let fx14 = seed_fx(&pool, "expire").await;
        let fake14 = FakeProvider::new();
        connect_wallet(&pool, &fx14, Arc::new(fake14.clone())).await;
        let svc14 = purchase_service(&pool, Some(Arc::new(fake14.clone())));
        let answer = svc14
            .request_purchase(&run(&fx14), "op-expire", &request_args(500))
            .await
            .expect("request");
        let id14 = answer.into_value()["id"].as_str().expect("id").to_owned();
        sqlx::query(r#"UPDATE purchases SET "createdAt" = now() - interval '36 minutes' WHERE id = $1"#)
            .bind(&id14)
            .execute(&pool)
            .await
            .unwrap();
        let before = fake14.get_calls();
        svc14.poll_purchase(&id14).await.expect("poll expired");
        assert_eq!(fake14.get_calls(), before, "wallet not asked");
        let stored: String = sqlx::query_scalar("SELECT status FROM purchases WHERE id = $1")
            .bind(&id14)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(stored, "expired");
        let released: i64 = count(&pool, "SELECT COUNT(*) FROM payments WHERE \"operationKey\" = 'op-expire' AND \"releasedAt\" IS NOT NULL", "op-expire").await;
        assert_eq!(released, 1, "expiry releases the count");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn detached_bot_and_reconnect() {
    let _url = test_url();
    with_database(|pool| async move {
        // Test 13: chat cleared, bot archived, member
        // removed -> no run; polling goes on; expiry
        // releases without a run.
        let fx = seed_fx(&pool, "detach").await;
        let fake = FakeProvider::with_statuses(vec![PurchaseStatus::NeedsAction]);
        connect_wallet(&pool, &fx, Arc::new(fake.clone())).await;
        let svc = purchase_service(&pool, Some(Arc::new(fake.clone())));
        let answer = svc
            .request_purchase(&run(&fx), "op-detach", &request_args(500))
            .await
            .expect("request");
        let id = answer.into_value()["id"].as_str().expect("id").to_owned();
        sqlx::query(r#"UPDATE threads SET "historyCompactionGeneration" = "historyCompactionGeneration" + 1 WHERE id = $1"#)
            .bind(&fx.thread)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(r#"UPDATE bots SET "archivedAt" = now() WHERE id = $1"#)
            .bind(&fx.bot)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(r#"DELETE FROM space_members WHERE "spaceId" = $1 AND "userId" = $2"#)
            .bind(&fx.space)
            .bind(&fx.user)
            .execute(&pool)
            .await
            .unwrap();
        svc.poll_purchase(&id).await.expect("poll detached");
        assert_eq!(wake_runs(&pool, &fx.space).await.len(), 0);
        let stored: String = sqlx::query_scalar("SELECT status FROM purchases WHERE id = $1")
            .bind(&id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(stored, "needs_action", "polling went on");
        let next_poll: Option<bool> = sqlx::query_scalar(
            r#"SELECT "nextPollAt" IS NOT NULL FROM purchases WHERE id = $1"#,
        )
        .bind(&id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(next_poll, Some(true));
        sqlx::query(r#"UPDATE purchases SET "createdAt" = now() - interval '36 minutes' WHERE id = $1"#)
            .bind(&id)
            .execute(&pool)
            .await
            .unwrap();
        svc.poll_purchase(&id).await.expect("poll expiry");
        assert_eq!(wake_runs(&pool, &fx.space).await.len(), 0);
        let released: i64 = count(&pool, "SELECT COUNT(*) FROM payments WHERE \"operationKey\" = 'op-detach' AND \"releasedAt\" IS NOT NULL", "op-detach").await;
        assert_eq!(released, 1);

        // Test 15: wallet disconnected -> retry in
        // 30 s; reconnected -> settles.
        let fx15 = seed_fx(&pool, "reconnect").await;
        let fake15 = FakeProvider::new();
        connect_wallet(&pool, &fx15, Arc::new(fake15.clone())).await;
        let svc15 = purchase_service(&pool, Some(Arc::new(fake15.clone())));
        let answer = svc15
            .request_purchase(&run(&fx15), "op-reconnect", &request_args(500))
            .await
            .expect("request");
        let id15 = answer.into_value()["id"].as_str().expect("id").to_owned();
        sqlx::query(r#"UPDATE payment_wallets SET status = 'connecting' WHERE "userId" = $1"#)
            .bind(&fx15.user)
            .execute(&pool)
            .await
            .unwrap();
        let before = fake15.get_calls();
        svc15.poll_purchase(&id15).await.expect("poll disconnected");
        assert_eq!(fake15.get_calls(), before);
        let deferred: bool = sqlx::query_scalar(
            r#"SELECT "nextPollAt" > now() + interval '20 seconds' AND "nextPollAt" < now() + interval '40 seconds' FROM purchases WHERE id = $1"#,
        )
        .bind(&id15)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(deferred, "retry scheduled about 30 s out");
        sqlx::query(r#"UPDATE payment_wallets SET status = 'connected' WHERE "userId" = $1"#)
            .bind(&fx15.user)
            .execute(&pool)
            .await
            .unwrap();
        svc15.poll_purchase(&id15).await.expect("poll reconnected");
        let stored: String = sqlx::query_scalar("SELECT status FROM purchases WHERE id = $1")
            .bind(&id15)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(stored, "approved");

        // Test 16: a lost poll job is re-enqueued by
        // the sweep.
        let fx16 = seed_fx(&pool, "sweep").await;
        let emulator16: Arc<dyn WalletProvider> = Arc::new(EmulatorWalletProvider::new());
        connect_wallet(&pool, &fx16, emulator16.clone()).await;
        let svc16 = purchase_service(&pool, Some(emulator16));
        let answer = svc16
            .request_purchase(&run(&fx16), "op-sweep", &request_args(500))
            .await
            .expect("request");
        let _id16 = answer.into_value()["id"].as_str().expect("id").to_owned();
        let job_count = |pool: PgPool| async move {
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM rakazo_jobs WHERE task = 'purchase.poll'")
                .fetch_one(&pool)
                .await
                .unwrap()
        };
        let before = job_count(pool.clone()).await;
        sqlx::query("DELETE FROM rakazo_jobs WHERE task = 'purchase.poll'")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(job_count(pool.clone()).await, 0);
        sqlx::query(r#"UPDATE purchases SET "nextPollAt" = now() - interval '1 second' WHERE "userId" = $1"#)
            .bind(&fx16.user)
            .execute(&pool)
            .await
            .unwrap();
        svc16.reconcile_due_purchases().await.expect("sweep");
        let _ = before;
        let jobs_after = job_count(pool.clone()).await;
        assert_eq!(jobs_after, 1, "only the due purchase is re-enqueued");
        let payload: Option<serde_json::Value> = sqlx::query_scalar(
            "SELECT payload FROM rakazo_jobs WHERE task = 'purchase.poll'",
        )
        .fetch_optional(&pool)
        .await
        .unwrap();
        assert!(
            payload
                .as_ref()
                .map(|v| v.to_string().contains(&_id16))
                .unwrap_or(false),
            "sweep job carries the purchase"
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn fills_isolation_and_redactions() {
    let _url = test_url();
    with_database(|pool| async move {
        let fx = seed_fx(&pool, "fill").await;
        let emulator: Arc<dyn WalletProvider> = Arc::new(EmulatorWalletProvider::new());
        connect_wallet(&pool, &fx, emulator.clone()).await;
        let svc = purchase_service(&pool, Some(emulator));
        let answer = svc
            .request_purchase(&run(&fx), "op-fill", &request_args(500))
            .await
            .expect("request");
        let id = answer.into_value()["id"].as_str().expect("id").to_owned();

        // Test 19 (F1): not approved yet.
        let early = svc.card_fill(&run(&fx), &id, "number").await.expect("fill");
        assert_eq!(
            early.into_value()["error"],
            "The purchase is not approved. Check purchase_status."
        );

        svc.poll_purchase(&id).await.expect("poll approved");

        // F1 on a pay-token purchase: no card.
        let token_answer = svc
            .request_purchase(
                &run(&fx),
                "op-token",
                &json!({
                    "merchantName": "Shop",
                    "merchantUrl": "https://shop.example/checkout",
                    "merchantAccountId": "acct_1",
                    "amount": 500,
                    "currency": "usd",
                    "reason": "x".repeat(120)
                }),
            )
            .await
            .expect("token request");
        let token_id = token_answer.into_value()["id"].as_str().expect("id").to_owned();
        svc.poll_purchase(&token_id).await.expect("poll token approved");
        let on_token = svc.card_fill(&run(&fx), &token_id, "number").await.expect("fill");
        assert_eq!(
            on_token.into_value()["error"],
            "This purchase pays without a card. Check purchase_status."
        );

        // F2/F3: number, expiry, postal code.
        let number = svc.card_fill(&run(&fx), &id, "number").await.expect("number fill");
        let number = number.into_value();
        assert_eq!(number["text"], "4242424242424242");
        assert_eq!(number["origin"], "https://shop.example");
        assert!(number["redactions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r == "4242 4242 4242 4242"));
        let expiry = svc.card_fill(&run(&fx), &id, "expiry").await.expect("expiry fill");
        assert_eq!(expiry.into_value()["text"], "12/34");
        let postal = svc.card_fill(&run(&fx), &id, "postal_code").await.expect("postal fill");
        assert_eq!(postal.into_value()["error"], "This card has no billing postal code.");

        // F4 on a card purchase: no pay token.
        let no_token = svc.pay_token_fill(&run(&fx), &id).await.expect("token fill");
        assert_eq!(
            no_token.into_value()["error"],
            "This purchase has no pay token. Check purchase_status."
        );

        // Unknown purchase in every fill.
        for outcome in [
            svc.card_fill(&run(&fx), "nope", "number").await.expect("fill"),
            svc.pay_token_fill(&run(&fx), "nope").await.expect("fill"),
        ] {
            assert_eq!(outcome.into_value()["error"], "Unknown purchase.");
        }

        // No provider configured.
        let bare = purchase_service(&pool, None);
        let refused = bare.card_fill(&run(&fx), &id, "number").await.expect("fill");
        assert_eq!(refused.into_value()["error"], "No wallet is available.");

        // Test 18: another bot, member or space gets
        // Unknown purchase.
        let other_bot = PurchaseRun {
            bot_id: "someone-else".to_owned(),
            ..run(&fx)
        };
        let unknown = svc
            .purchase_status(&other_bot, &json!({ "id": id }))
            .await
            .expect("status");
        assert_eq!(unknown.into_value()["error"], "Unknown purchase.");
        let other_user = PurchaseRun {
            user_id: "someone-else".to_owned(),
            ..run(&fx)
        };
        let unknown = svc
            .purchase_status(&other_user, &json!({ "id": id }))
            .await
            .expect("status");
        assert_eq!(unknown.into_value()["error"], "Unknown purchase.");
        let other_space = PurchaseRun {
            space_id: "somewhere-else".to_owned(),
            ..run(&fx)
        };
        let unknown = svc
            .purchase_status(&other_space, &json!({ "id": id }))
            .await
            .expect("status");
        assert_eq!(unknown.into_value()["error"], "Unknown purchase.");

        // Test 20: two fills at once seal one value.
        let fx20 = seed_fx(&pool, "seal").await;
        let emulator20: Arc<dyn WalletProvider> = Arc::new(EmulatorWalletProvider::new());
        connect_wallet(&pool, &fx20, emulator20.clone()).await;
        let svc20 = purchase_service(&pool, Some(emulator20));
        let id20 = request_and_approve(&pool, &fx20, &svc20, "op-seal").await;
        // Clear any sealed value from the approve read.
        sqlx::query(r#"UPDATE purchases SET "cardCiphertext" = NULL WHERE id = $1"#)
            .bind(&id20)
            .execute(&pool)
            .await
            .unwrap();
        let mut handles = Vec::new();
        for _ in 0..2 {
            let svc = PurchaseService::new(
                pool.clone(),
                secrets(),
                Some(Arc::new(EmulatorWalletProvider::new())),
                Arc::new(PgJobQueue::new(pool.clone())),
                None,
            );
            let run = run(&fx20);
            let id = id20.clone();
            handles.push(tokio::spawn(async move {
                svc.card_fill(&run, &id, "number").await
            }));
        }
        for handle in handles {
            let filled = handle.await.unwrap().expect("fill");
            assert_eq!(filled.into_value()["text"], "4242424242424242");
        }
        let sealed: Option<String> = sqlx::query_scalar("SELECT \"cardCiphertext\" FROM purchases WHERE id = $1")
            .bind(&id20)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(sealed.is_some(), "one sealed value");

        // Test 21: redactions skip values older than
        // 7 days and unreadable ones, without failing.
        let forms = svc.load_purchase_redactions(&run(&fx)).await.expect("redactions");
        assert!(forms.iter().any(|f| f == "4242 4242 4242 4242"), "{forms:?}");
        sqlx::query(r#"UPDATE purchases SET "createdAt" = now() - interval '8 days' WHERE id = $1"#)
            .bind(&id)
            .execute(&pool)
            .await
            .unwrap();
        let forms = svc.load_purchase_redactions(&run(&fx)).await.expect("redactions");
        assert!(!forms.iter().any(|f| f.contains("4242")), "old card not loaded: {forms:?}");
        // Corrupt the token purchase's sealed token;
        // loading still answers.
        sqlx::query(r#"UPDATE purchases SET "tokenCiphertext" = 'garbage', "createdAt" = now() WHERE id = $1"#)
            .bind(&token_id)
            .execute(&pool)
            .await
            .unwrap();
        let _ = svc.load_purchase_redactions(&run(&fx)).await.expect("redactions survive corruption");
    })
    .await;
}
