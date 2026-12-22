#![allow(clippy::too_many_arguments)]

//! BIL-16 acceptance: the stored wallet over Postgres
//! with a scripted provider — sign-in lifecycle,
//! claims, races, refresh, isolation, the unreachable
//! store, and a TypeScript-shaped sealed fixture.

use std::sync::{Arc, Mutex};

use axum::Extension;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::{Duration, Utc};
use http_body_util::BodyExt;
use serde_json::json;
use sqlx::PgPool;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use tower::ServiceExt;

use rakazo_api::auth_guard::ActorContext;
use rakazo_api::payment_wallet_pg::router_pg;
use rakazo_contracts::billing::PaymentWalletStatus;
use rakazo_contracts::ids::{Actor, Id};
use rakazo_core::payment_wallet::{
    ConnectResult, ConnectStart, PurchaseCredentialKind, PurchaseRequest, PurchaseSnapshot,
    WalletCredential, WalletError, WalletFuture, WalletProvider,
};
use rakazo_db::payment_wallets::{
    PaymentWalletService, WalletActor, WalletServiceError, payment_wallet_record_id,
};
use rakazo_db::secrets::{BoxFut, PutOptions, RemoteSecrets, SecretError, SecretStore, StoredSecret};

const KEY: &str = "bil16-test-encryption-key-0123456789";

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
        sqlx::query_scalar("SELECT 'wallet_' || replace(gen_random_uuid()::text, '-', '')")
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

async fn seed_user(pool: &PgPool, id: &str) {
    sqlx::query(
        r#"INSERT INTO "user" (id, name, email, "emailVerified", timezone, "updatedAt")
           VALUES ($1, 'Wallet User', $2, true, 'UTC', now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(id)
    .bind(format!("{id}@example.test"))
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_space(pool: &PgPool, space: &str) {
    sqlx::query(
        r#"INSERT INTO organization (id, name, slug, "createdAt")
           VALUES ('org-wallet', 'Org', 'org-wallet', now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO spaces (id, "organizationId", name, "createdAt", "isDefault")
           VALUES ($1, 'org-wallet', 'Space', now(), false) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(space)
    .execute(pool)
    .await
    .unwrap();
}

#[derive(Clone, Copy, PartialEq)]
enum PollMode {
    ConnectedNow,
    PendingSlowOnce,
    Failed,
    Expired,
    SlowConnected,
}

#[derive(Clone, Copy, PartialEq)]
enum RefreshMode {
    NewToken,
    Disconnected,
    Failed503,
}

struct FakeState {
    begin_url: String,
    begin_interval_ms: i64,
    poll_mode: PollMode,
    poll_calls: usize,
    begin_calls: usize,
    refresh_mode: RefreshMode,
    refresh_calls: usize,
    refresh_presented: Vec<String>,
    disconnect_secrets: Vec<String>,
    token_seq: usize,
}

#[derive(Clone)]
struct FakeProvider {
    state: Arc<Mutex<FakeState>>,
}

impl FakeProvider {
    fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(FakeState {
                begin_url: "https://wallet.example/connect".to_owned(),
                begin_interval_ms: 1000,
                poll_mode: PollMode::ConnectedNow,
                poll_calls: 0,
                begin_calls: 0,
                refresh_mode: RefreshMode::NewToken,
                refresh_calls: 0,
                refresh_presented: Vec::new(),
                disconnect_secrets: Vec::new(),
                token_seq: 0,
            })),
        }
    }

    fn set_poll(&self, mode: PollMode) {
        self.state.lock().unwrap().poll_mode = mode;
    }
    fn set_refresh(&self, mode: RefreshMode) {
        self.state.lock().unwrap().refresh_mode = mode;
    }
    fn poll_calls(&self) -> usize {
        self.state.lock().unwrap().poll_calls
    }
    fn refresh_calls(&self) -> usize {
        self.state.lock().unwrap().refresh_calls
    }
    fn disconnect_secrets(&self) -> Vec<String> {
        self.state.lock().unwrap().disconnect_secrets.clone()
    }
    fn next_token(state: &mut FakeState) -> WalletCredential {
        state.token_seq += 1;
        WalletCredential {
            secret: format!("fake_token_{}", state.token_seq),
            refresh_at: Some(Utc::now() + Duration::hours(1)),
        }
    }
}

const CREDENTIALS: &[PurchaseCredentialKind] = &[PurchaseCredentialKind::Card];

impl WalletProvider for FakeProvider {
    fn id(&self) -> &str {
        "fake"
    }
    fn display_name(&self) -> &str {
        "Fake Wallet"
    }
    fn credentials(&self) -> &[PurchaseCredentialKind] {
        CREDENTIALS
    }

    fn begin_connect<'a>(&'a self, _client_name: &'a str) -> WalletFuture<'a, ConnectStart> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            state.begin_calls += 1;
            let n = state.begin_calls;
            Ok(ConnectStart {
                state: format!("state-{n}"),
                verification_url: format!("{}/{}", state.begin_url, n),
                user_code: "FAKE-CODE".to_owned(),
                expires_at: Utc::now() + Duration::minutes(15),
                interval_ms: state.begin_interval_ms,
            })
        })
    }

    fn poll_connect<'a>(&'a self, _state: &'a str) -> WalletFuture<'a, ConnectResult> {
        Box::pin(async move {
            let mode = {
                let mut state = self.state.lock().unwrap();
                state.poll_calls += 1;
                state.poll_mode
            };
            match mode {
                PollMode::ConnectedNow => {
                    let mut state = self.state.lock().unwrap();
                    Ok(ConnectResult::Connected {
                        credential: Self::next_token(&mut state),
                    })
                }
                PollMode::PendingSlowOnce => {
                    let mut state = self.state.lock().unwrap();
                    if state.poll_calls == 1 {
                        Ok(ConnectResult::Pending { slow_down: true })
                    } else {
                        Ok(ConnectResult::Connected {
                            credential: Self::next_token(&mut state),
                        })
                    }
                }
                PollMode::Failed => Err(WalletError::Failed("http_500")),
                PollMode::Expired => Ok(ConnectResult::Expired),
                PollMode::SlowConnected => {
                    tokio::time::sleep(std::time::Duration::from_millis(600)).await;
                    let mut state = self.state.lock().unwrap();
                    Ok(ConnectResult::Connected {
                        credential: Self::next_token(&mut state),
                    })
                }
            }
        })
    }

    fn refresh<'a>(
        &'a self,
        credential: &'a WalletCredential,
    ) -> WalletFuture<'a, WalletCredential> {
        Box::pin(async move {
            let mode = {
                let mut state = self.state.lock().unwrap();
                state.refresh_calls += 1;
                state.refresh_presented.push(credential.secret.clone());
                state.refresh_mode
            };
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            match mode {
                RefreshMode::NewToken => {
                    let mut state = self.state.lock().unwrap();
                    Ok(Self::next_token(&mut state))
                }
                RefreshMode::Disconnected => Err(WalletError::Disconnected),
                RefreshMode::Failed503 => Err(WalletError::Failed("http_503")),
            }
        })
    }

    fn disconnect<'a>(&'a self, credential: &'a WalletCredential) -> WalletFuture<'a, ()> {
        Box::pin(async move {
            self.state
                .lock()
                .unwrap()
                .disconnect_secrets
                .push(credential.secret.clone());
            Ok(())
        })
    }

    fn create_purchase<'a>(
        &'a self,
        _credential: &'a WalletCredential,
        _request: &'a PurchaseRequest,
    ) -> WalletFuture<'a, PurchaseSnapshot> {
        Box::pin(async { Err(WalletError::Failed("unused")) })
    }
    fn get_purchase<'a>(
        &'a self,
        _credential: &'a WalletCredential,
        _id: &'a str,
    ) -> WalletFuture<'a, PurchaseSnapshot> {
        Box::pin(async { Err(WalletError::Failed("unused")) })
    }
    fn reveal_card<'a>(
        &'a self,
        _credential: &'a WalletCredential,
        _id: &'a str,
    ) -> WalletFuture<'a, rakazo_core::payment_wallet::CardSecret> {
        Box::pin(async { Err(WalletError::Failed("unused")) })
    }
    fn reveal_pay_token<'a>(
        &'a self,
        _credential: &'a WalletCredential,
        _id: &'a str,
    ) -> WalletFuture<'a, String> {
        Box::pin(async { Err(WalletError::Failed("unused")) })
    }
    fn read_http_payment_challenge<'a>(
        &'a self,
        _www_authenticate: &'a str,
    ) -> WalletFuture<'a, Option<rakazo_core::payment_wallet::HttpPaymentChallenge>> {
        Box::pin(async { Ok(None) })
    }
    fn authorize_http_payment<'a>(
        &'a self,
        _credential: &'a WalletCredential,
        _id: &'a str,
        _approved: &'a str,
        _www_authenticate: &'a str,
    ) -> WalletFuture<'a, rakazo_core::payment_wallet::HttpPaymentAuthorization> {
        Box::pin(async { Err(WalletError::Failed("unused")) })
    }
}

struct DownRemote;

impl RemoteSecrets for DownRemote {
    fn reference_for(&self, record_id: &str) -> String {
        format!("remote-wallet:{record_id}")
    }
    fn put<'a>(
        &'a self,
        _record_id: &'a str,
        _plaintext: &'a str,
    ) -> BoxFut<'a, Result<StoredSecret, SecretError>> {
        Box::pin(async { Err(SecretError::Unavailable) })
    }
    fn load<'a>(
        &'a self,
        _reference: &'a str,
        _record_id: &'a str,
    ) -> BoxFut<'a, Result<rakazo_db::secrets::SecretText, SecretError>> {
        Box::pin(async { Err(SecretError::Unavailable) })
    }
    fn delete<'a>(
        &'a self,
        _reference: &'a str,
        _record_id: &'a str,
    ) -> BoxFut<'a, Result<(), SecretError>> {
        Box::pin(async { Err(SecretError::Unavailable) })
    }
    fn owns(&self, reference: &str) -> bool {
        reference.starts_with("remote-wallet:")
    }
}

fn service(pool: &PgPool, fake: &FakeProvider) -> Arc<PaymentWalletService> {
    Arc::new(PaymentWalletService::new(
        pool.clone(),
        Arc::new(SecretStore::with_key(KEY.to_owned())),
        Some(Arc::new(fake.clone())),
    ))
}

fn actor(user: &str, space: &str) -> WalletActor {
    WalletActor {
        user_id: user.to_owned(),
        space_id: space.to_owned(),
    }
}

async fn force_due(pool: &PgPool, user: &str) {
    sqlx::query(r#"UPDATE payment_wallets SET "nextPollAt" = now() - interval '1 second' WHERE "userId" = $1"#)
        .bind(user)
        .execute(pool)
        .await
        .unwrap();
}

async fn connect_and_connect(pool: &PgPool, svc: &PaymentWalletService, a: &WalletActor) {
    let started = svc.connect(a).await.expect("connect");
    assert!(matches!(started, PaymentWalletStatus::Connecting { .. }), "{started:?}");
    force_due(pool, &a.user_id).await;
    let status = svc.status(a).await.expect("status");
    assert!(matches!(status, PaymentWalletStatus::Connected { .. }), "{status:?}");
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn lifecycle_slow_down_error_and_expiry() {
    let _url = test_url();
    with_database(|pool| async move {
        let user = format!("u_life_{}", nonce());
        let space = format!("space_life_{}", nonce());
        seed_user(&pool, &user).await;
        seed_space(&pool, &space).await;
        let a = actor(&user, &space);

        // Test 1: before due, no provider call; when
        // due, connected with one security event.
        let fake = FakeProvider::new();
        fake.state.lock().unwrap().begin_interval_ms = 60_000;
        let svc = service(&pool, &fake);
        svc.connect(&a).await.expect("connect");
        let status = svc.status(&a).await.expect("early status");
        assert!(matches!(status, PaymentWalletStatus::Connecting { .. }), "{status:?}");
        assert_eq!(fake.poll_calls(), 0);
        force_due(&pool, &user).await;
        let status = svc.status(&a).await.expect("due status");
        assert!(matches!(status, PaymentWalletStatus::Connected { .. }), "{status:?}");
        assert_eq!(fake.poll_calls(), 1);
        let events: i64 = sqlx::query_scalar(
            r#"SELECT COUNT(*) FROM security_events WHERE "userId" = $1 AND type = 'credential.created'"#,
        )
        .bind(&user)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(events, 1);

        // Test 4: slow down grows the interval by 5 s
        // and stores it.
        let user2 = format!("u_slow_{}", nonce());
        seed_user(&pool, &user2).await;
        let a2 = actor(&user2, &space);
        let fake2 = FakeProvider::new();
        fake2.set_poll(PollMode::PendingSlowOnce);
        let svc2 = service(&pool, &fake2);
        svc2.connect(&a2).await.expect("connect");
        force_due(&pool, &user2).await;
        let status = svc2.status(&a2).await.expect("slow status");
        assert!(matches!(status, PaymentWalletStatus::Connecting { .. }), "{status:?}");
        let interval: i32 =
            sqlx::query_scalar(r#"SELECT "pollIntervalMs" FROM payment_wallets WHERE "userId" = $1"#)
                .bind(&user2)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(interval, 6000);

        // Test 5: provider error leaves the sign-in
        // connecting, checked again after the interval.
        let user3 = format!("u_err_{}", nonce());
        seed_user(&pool, &user3).await;
        let a3 = actor(&user3, &space);
        let fake3 = FakeProvider::new();
        fake3.set_poll(PollMode::Failed);
        let svc3 = service(&pool, &fake3);
        svc3.connect(&a3).await.expect("connect");
        force_due(&pool, &user3).await;
        let status = svc3.status(&a3).await.expect("error status");
        assert!(matches!(status, PaymentWalletStatus::Connecting { .. }), "{status:?}");
        assert_eq!(fake3.poll_calls(), 1);
        let again = svc3.status(&a3).await.expect("immediate status");
        assert!(matches!(again, PaymentWalletStatus::Connecting { .. }), "{again:?}");
        assert_eq!(fake3.poll_calls(), 1, "checked again only after the interval");

        // Test 6: expired removes the row.
        let user4 = format!("u_exp_{}", nonce());
        seed_user(&pool, &user4).await;
        let a4 = actor(&user4, &space);
        let fake4 = FakeProvider::new();
        fake4.set_poll(PollMode::Expired);
        let svc4 = service(&pool, &fake4);
        svc4.connect(&a4).await.expect("connect");
        force_due(&pool, &user4).await;
        let status = svc4.status(&a4).await.expect("expired status");
        assert_eq!(status, PaymentWalletStatus::Disconnected);
        let rows: i64 = sqlx::query_scalar(r#"SELECT COUNT(*) FROM payment_wallets WHERE "userId" = $1"#)
            .bind(&user4)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rows, 0);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn restart_and_single_claim() {
    let _url = test_url();
    with_database(|pool| async move {
        let space = format!("space_restart_{}", nonce());
        seed_space(&pool, &space).await;

        // Test 2: a fresh service (new process shape)
        // finishes the sign-in the first one started.
        let user = format!("u_restart_{}", nonce());
        seed_user(&pool, &user).await;
        let a = actor(&user, &space);
        let fake = FakeProvider::new();
        service(&pool, &fake).connect(&a).await.expect("connect");
        force_due(&pool, &user).await;
        let restarted = service(&pool, &fake);
        let status = restarted.status(&a).await.expect("status after restart");
        assert!(matches!(status, PaymentWalletStatus::Connected { .. }), "{status:?}");

        // Test 3: ten status calls at once when due
        // poll the provider once.
        let user2 = format!("u_claim_{}", nonce());
        seed_user(&pool, &user2).await;
        let a2 = actor(&user2, &space);
        let fake2 = FakeProvider::new();
        let svc = service(&pool, &fake2);
        svc.connect(&a2).await.expect("connect");
        force_due(&pool, &user2).await;
        let mut handles = Vec::new();
        for _ in 0..10 {
            let svc = svc.clone();
            let a2 = a2.clone();
            handles.push(tokio::spawn(async move { svc.status(&a2).await }));
        }
        for handle in handles {
            handle.await.unwrap().expect("status");
        }
        assert_eq!(fake2.poll_calls(), 1);
        let status = svc.status(&a2).await.expect("final status");
        assert!(matches!(status, PaymentWalletStatus::Connected { .. }), "{status:?}");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn races_with_disconnect_and_reconnect() {
    let _url = test_url();
    with_database(|pool| async move {
        let space = format!("space_race_{}", nonce());
        seed_space(&pool, &space).await;

        // Test 7: disconnect while a check waits: the
        // late credential is revoked, not stored.
        let user = format!("u_disc_{}", nonce());
        seed_user(&pool, &user).await;
        let a = actor(&user, &space);
        let fake = FakeProvider::new();
        fake.set_poll(PollMode::SlowConnected);
        let svc = service(&pool, &fake);
        svc.connect(&a).await.expect("connect");
        force_due(&pool, &user).await;
        let waiting = {
            let svc = svc.clone();
            let a = a.clone();
            tokio::spawn(async move { svc.status(&a).await })
        };
        // Wait until the provider check is actually running.
        while fake.poll_calls() == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let gone = svc.disconnect(&a).await.expect("disconnect");
        assert_eq!(gone, PaymentWalletStatus::Disconnected);
        let status = waiting.await.unwrap().expect("waiting status");
        assert_eq!(status, PaymentWalletStatus::Disconnected);
        assert_eq!(fake.disconnect_secrets().len(), 1, "late credential revoked");
        let rows: i64 = sqlx::query_scalar(r#"SELECT COUNT(*) FROM payment_wallets WHERE "userId" = $1"#)
            .bind(&user)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rows, 0);

        // Test 8: connect again while a check waits:
        // the new sign-in survives.
        let user2 = format!("u_recon_{}", nonce());
        seed_user(&pool, &user2).await;
        let a2 = actor(&user2, &space);
        let fake2 = FakeProvider::new();
        fake2.set_poll(PollMode::SlowConnected);
        let svc2 = service(&pool, &fake2);
        svc2.connect(&a2).await.expect("first connect");
        force_due(&pool, &user2).await;
        let waiting = {
            let svc = svc2.clone();
            let a = a2.clone();
            tokio::spawn(async move { svc.status(&a).await })
        };
        while fake2.poll_calls() == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let second = svc2.connect(&a2).await.expect("second connect");
        let PaymentWalletStatus::Connecting { verification_url, .. } = &second else {
            panic!("{second:?}");
        };
        assert!(verification_url.ends_with("/2"), "{verification_url}");
        let status = waiting.await.unwrap().expect("waiting status");
        let PaymentWalletStatus::Connecting { verification_url: after, .. } = &status else {
            panic!("{status:?}");
        };
        assert!(after.ends_with("/2"), "new sign-in survives: {after}");
        assert_eq!(fake2.disconnect_secrets().len(), 1, "stale credential revoked");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn bad_url_reconnect_and_refresh_paths() {
    let _url = test_url();
    with_database(|pool| async move {
        let space = format!("space_misc_{}", nonce());
        seed_space(&pool, &space).await;

        // Test 9: an http or userinfo address refuses
        // with the W2 text and stores nothing.
        for bad_url in ["http://wallet.example/connect", "https://user@wallet.example/connect"] {
            let user = format!("u_bad_{}", nonce());
            seed_user(&pool, &user).await;
            let a = actor(&user, &space);
            let fake = FakeProvider::new();
            fake.state.lock().unwrap().begin_url = bad_url.to_owned();
            let svc = service(&pool, &fake);
            let error = svc.connect(&a).await.expect_err("bad url refused");
            assert!(
                matches!(error, WalletServiceError::Rejected(ref m) if m == "Could not open wallet sign-in."),
                "{error:?}"
            );
            let rows: i64 = sqlx::query_scalar(r#"SELECT COUNT(*) FROM payment_wallets WHERE "userId" = $1"#)
                .bind(&user)
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(rows, 0);
        }

        // Test 10: reconnecting a connected wallet
        // revokes the old credential once.
        let user = format!("u_re10_{}", nonce());
        seed_user(&pool, &user).await;
        let a = actor(&user, &space);
        let fake = FakeProvider::new();
        let svc = service(&pool, &fake);
        connect_and_connect(&pool, &svc, &a).await;
        assert_eq!(fake.disconnect_secrets().len(), 0);
        svc.connect(&a).await.expect("reconnect");
        assert_eq!(fake.disconnect_secrets(), vec!["fake_token_1".to_owned()]);

        // Test 11: eight concurrent credential loads
        // with a due refresh refresh once and all see
        // the new credential.
        let user2 = format!("u_ref_{}", nonce());
        seed_user(&pool, &user2).await;
        let a2 = actor(&user2, &space);
        let fake2 = FakeProvider::new();
        let svc2 = service(&pool, &fake2);
        connect_and_connect(&pool, &svc2, &a2).await;
        sqlx::query(r#"UPDATE payment_wallets SET "refreshAt" = now() - interval '1 second' WHERE "userId" = $1"#)
            .bind(&user2)
            .execute(&pool)
            .await
            .unwrap();
        let mut handles = Vec::new();
        for _ in 0..8 {
            let svc = svc2.clone();
            let a2 = a2.clone();
            handles.push(tokio::spawn(async move {
                // The lock wait is bounded (10 s in TS
                // too); a waiter that times out retries
                // and adopts the refreshed credential.
                let mut last_err = None;
                for _ in 0..4 {
                    match svc
                        .with_wallet_credential(&a2, |credential| async move {
                            Ok::<String, WalletError>(credential.secret)
                        })
                        .await
                    {
                        Ok(secret) => return Ok(secret),
                        Err(error) => last_err = Some(error),
                    }
                }
                Err(last_err.unwrap())
            }));
        }
        for handle in handles {
            let secret = handle.await.unwrap().expect("credential");
            assert_eq!(secret, "fake_token_2");
        }
        assert_eq!(fake2.refresh_calls(), 1);

        // Test 12: refresh Disconnected removes the row.
        sqlx::query(r#"UPDATE payment_wallets SET "refreshAt" = now() - interval '1 second' WHERE "userId" = $1"#)
            .bind(&user2)
            .execute(&pool)
            .await
            .unwrap();
        fake2.set_refresh(RefreshMode::Disconnected);
        let error = svc2
            .with_wallet_credential(&a2, |_c| async { Ok::<(), WalletError>(()) })
            .await
            .expect_err("refresh disconnected");
        assert!(matches!(error, WalletServiceError::Disconnected), "{error:?}");
        let rows: i64 = sqlx::query_scalar(r#"SELECT COUNT(*) FROM payment_wallets WHERE "userId" = $1"#)
            .bind(&user2)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rows, 0);

        // Test 13: refresh 503 leaves the row unchanged.
        let user3 = format!("u_ref5_{}", nonce());
        seed_user(&pool, &user3).await;
        let a3 = actor(&user3, &space);
        let fake3 = FakeProvider::new();
        let svc3 = service(&pool, &fake3);
        connect_and_connect(&pool, &svc3, &a3).await;
        let before: String =
            sqlx::query_scalar(r#"SELECT ciphertext FROM payment_wallets WHERE "userId" = $1"#)
                .bind(&user3)
                .fetch_one(&pool)
                .await
                .unwrap();
        sqlx::query(r#"UPDATE payment_wallets SET "refreshAt" = now() - interval '1 second' WHERE "userId" = $1"#)
            .bind(&user3)
            .execute(&pool)
            .await
            .unwrap();
        fake3.set_refresh(RefreshMode::Failed503);
        let error = svc3
            .with_wallet_credential(&a3, |_c| async { Ok::<(), WalletError>(()) })
            .await
            .expect_err("refresh 503");
        assert!(matches!(error, WalletServiceError::ProviderFailed("http_503")), "{error:?}");
        let after: String =
            sqlx::query_scalar(r#"SELECT ciphertext FROM payment_wallets WHERE "userId" = $1"#)
                .bind(&user3)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(before, after);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn isolation_spaces_and_store_failures() {
    let _url = test_url();
    with_database(|pool| async move {
        let space = format!("space_iso_{}", nonce());
        let space2 = format!("space_iso2_{}", nonce());
        seed_space(&pool, &space).await;
        seed_space(&pool, &space2).await;

        // Test 14: another provider's row reads as
        // disconnected and is not deleted by status.
        let user = format!("u_other_{}", nonce());
        seed_user(&pool, &user).await;
        let a = actor(&user, &space);
        let fake = FakeProvider::new();
        let svc = service(&pool, &fake);
        sqlx::query(
            r#"INSERT INTO payment_wallets (id, "userId", provider, status, ciphertext, "createdAt", "updatedAt")
               VALUES ('row-other', $1, 'someone-else', 'connected', 'sealed', now(), now())"#,
        )
        .bind(&user)
        .execute(&pool)
        .await
        .unwrap();
        let status = svc.status(&a).await.expect("status");
        assert_eq!(status, PaymentWalletStatus::Disconnected);
        let rows: i64 = sqlx::query_scalar(r#"SELECT COUNT(*) FROM payment_wallets WHERE "userId" = $1"#)
            .bind(&user)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rows, 1);

        // Test 15: the same person in two spaces sees
        // one wallet. Test 16: two persons do not share.
        let user_b = format!("u_iso_b_{}", nonce());
        seed_user(&pool, &user_b).await;
        let a_here = actor(&user, &space);
        let a_there = actor(&user, &space2);
        let b = actor(&user_b, &space);
        svc.connect(&a_here).await.expect("connect");
        let there = svc.status(&a_there).await.expect("status there");
        assert!(matches!(there, PaymentWalletStatus::Connecting { .. }), "{there:?}");
        let other = svc.status(&b).await.expect("other status");
        assert_eq!(other, PaymentWalletStatus::Disconnected);
        svc.connect(&b).await.expect("other connect");
        // Pin a's row not-due so its answer is the
        // stored sign-in, unaffected by b's connect.
        sqlx::query(r#"UPDATE payment_wallets SET "nextPollAt" = now() + interval '1 hour' WHERE "userId" = $1"#)
            .bind(&user)
            .execute(&pool)
            .await
            .unwrap();
        let still = svc.status(&a_here).await.expect("own status");
        assert!(matches!(still, PaymentWalletStatus::Connecting { .. }), "{still:?}");

        // Test 19: an unreachable store is an error and
        // the row stays.
        let user3 = format!("u_down_{}", nonce());
        seed_user(&pool, &user3).await;
        let a3 = actor(&user3, &space);
        sqlx::query(
            r#"INSERT INTO payment_wallets (id, "userId", provider, status, ciphertext, "verificationUrl", "expiresAt", "nextPollAt", "createdAt", "updatedAt")
               VALUES ('row-down', $1, 'fake', 'connecting', 'remote-wallet:ref', 'https://wallet.example/connect/1', now() + interval '1 hour', now() - interval '1 second', now(), now())"#,
        )
        .bind(&user3)
        .execute(&pool)
        .await
        .unwrap();
        let down = Arc::new(PaymentWalletService::new(
            pool.clone(),
            Arc::new(SecretStore::with_key(KEY.to_owned()).with_remote(Arc::new(DownRemote))),
            Some(Arc::new(FakeProvider::new())),
        ));
        let error = down.status(&a3).await.expect_err("store down");
        assert!(matches!(error, WalletServiceError::SecretUnavailable), "{error:?}");
        let rows: i64 = sqlx::query_scalar(r#"SELECT COUNT(*) FROM payment_wallets WHERE "userId" = $1"#)
            .bind(&user3)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rows, 1);

        // Test 20: a row sealed under the TypeScript
        // record id opens here and polls with its state.
        let user4 = format!("u_ts_{}", nonce());
        seed_user(&pool, &user4).await;
        let a4 = actor(&user4, &space);
        let store = SecretStore::with_key(KEY.to_owned());
        let sealed = store
            .put(
                &pool,
                &json!({ "state": "ts-state", "intervalMs": 1000 }).to_string(),
                PutOptions {
                    record_id: Some(payment_wallet_record_id(&user4)),
                    ephemeral: false,
                },
            )
            .await
            .expect("seal fixture");
        sqlx::query(
            r#"INSERT INTO payment_wallets (id, "userId", provider, status, ciphertext, "verificationUrl", "expiresAt", "nextPollAt", "pollIntervalMs", "createdAt", "updatedAt")
               VALUES ('row-ts', $1, 'fake', 'connecting', $2, 'https://wallet.example/connect/1', now() + interval '1 hour', now() - interval '1 second', 1000, now(), now())"#,
        )
        .bind(&user4)
        .bind(&sealed.reference)
        .execute(&pool)
        .await
        .unwrap();
        let fake4 = FakeProvider::new();
        let svc4 = service(&pool, &fake4);
        let status = svc4.status(&a4).await.expect("ts fixture status");
        assert!(matches!(status, PaymentWalletStatus::Connected { .. }), "{status:?}");
    })
    .await;
}

fn app_for(pool: &PgPool, fake: Option<&FakeProvider>, user: &str, space: &str) -> axum::Router {
    let provider: Option<Arc<dyn WalletProvider>> = fake.map(|f| Arc::new(f.clone()) as _);
    let router = router_pg(
        pool.clone(),
        Arc::new(SecretStore::with_key(KEY.to_owned())),
        provider,
    );
    let ctx = ActorContext {
        actor: Actor {
            user_id: Id::new(user).unwrap(),
            space_id: Id::new(space).unwrap(),
            email: "wallet@example.test".to_owned(),
            is_deployment_owner: false,
        },
        session_id: Some("session_1".to_owned()),
        space_paused: Some(false),
        user_labs: vec![],
        browser_session_cookie: None,
        native_session_id: None,
    };
    router.layer(Extension(ctx))
}

async fn post(app: &axum::Router, path: &str) -> (StatusCode, serde_json::Value) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(path)
                .header("content-type", "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
    )
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn router_level_auth_and_no_provider() {
    let _url = test_url();
    with_database(|pool| async move {
        let user = format!("u_router_{}", nonce());
        let space = format!("space_router_{}", nonce());
        seed_user(&pool, &user).await;
        seed_space(&pool, &space).await;

        // Test 17: signed out refuses.
        let anon = router_pg(
            pool.clone(),
            Arc::new(SecretStore::with_key(KEY.to_owned())),
            Some(Arc::new(FakeProvider::new())),
        );
        let (status, body) = post(&anon, "/rpc/paymentWallet/status").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert_eq!(body["code"], "UNAUTHORIZED", "{body}");

        // Test 18: no provider configured.
        let app = app_for(&pool, None, &user, &space);
        let (status, body) = post(&app, "/rpc/paymentWallet/status").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["status"], "disconnected", "{body}");
        let (status, body) = post(&app, "/rpc/paymentWallet/disconnect").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["status"], "disconnected", "{body}");
        let (status, body) = post(&app, "/rpc/paymentWallet/connect").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["code"], "NOT_FOUND", "{body}");

        // With a provider, connect answers connecting.
        let fake = FakeProvider::new();
        let app = app_for(&pool, Some(&fake), &user, &space);
        let (status, body) = post(&app, "/rpc/paymentWallet/connect").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["status"], "connecting", "{body}");
    })
    .await;
}
