//! BIL-5 acceptance over Postgres: `usage/limits`
//! answers the caller's subscription sign-ins (both
//! kinds, created first), leaves API-key, corrupt,
//! unreadable, reconnect-required and other people's
//! sign-ins out without provider calls, starts a
//! refresh for an expired token and answers from the
//! cache, honors the refresh target, hides unavailable
//! readings unless asked, and respects the provider
//! allowlist. Provider HTTP is a counting fake (L7);
//! tokens and ciphertexts never appear in answers.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Extension;
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::Utc;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sqlx::PgPool;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use tower::ServiceExt;

use rakazo_adapters::billing::BillingProvider;
use rakazo_adapters::billing::emulator::{BillingEmulator, BillingEmulatorOptions};
use rakazo_adapters::object_storage::BoxFuture;
use rakazo_adapters::plan_limits::{PlanLimitsHttp, PlanLimitsReader};
use rakazo_api::auth_guard::ActorContext;
use rakazo_api::billing_pg::BillingPg;
use rakazo_api::billing_pg::routes::merge_guarded;
use rakazo_contracts::ids::{Actor, Id};

const SECRET_KEY: &str = "plan-limits-test-secret-key-0123456789";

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
        sqlx::query_scalar("SELECT 'plan_limits_' || replace(gen_random_uuid()::text, '-', '')")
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

type RecordedCall = (String, Vec<(String, String)>);

#[derive(Default)]
struct FakeProviderHttp {
    calls: Mutex<Vec<RecordedCall>>,
    claude: Mutex<VecDeque<Option<Value>>>,
    chatgpt: Mutex<VecDeque<Option<Value>>>,
    delay_ms: u64,
}

impl FakeProviderHttp {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn calls_to(&self, needle: &str) -> Vec<RecordedCall> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(url, _)| url.contains(needle))
            .cloned()
            .collect()
    }

    fn total_calls(&self) -> usize {
        self.calls.lock().unwrap().len()
    }
}

impl PlanLimitsHttp for FakeProviderHttp {
    fn get_json<'a>(
        &'a self,
        url: &'a str,
        headers: &'a [(String, String)],
    ) -> BoxFuture<'a, Option<Value>> {
        self.calls
            .lock()
            .unwrap()
            .push((url.to_owned(), headers.to_vec()));
        Box::pin(async move {
            if self.delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(self.delay_ms)).await;
            }
            let queue = if url.contains("anthropic") {
                &self.claude
            } else {
                &self.chatgpt
            };
            queue
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Some(json!({})))
        })
    }
}

fn claude_body(used: f64) -> Value {
    json!({
        "five_hour": { "utilization": used, "resets_at": "2026-11-10T15:00:00Z" },
        "seven_day": { "utilization": 12, "resets_at": null }
    })
}

fn chatgpt_body(used: f64) -> Value {
    json!({
        "rate_limit": {
            "primary_window": {
                "used_percent": used,
                "limit_window_seconds": 18000,
                "reset_at": 1794326400
            },
            "secondary_window": {
                "used_percent": 20,
                "limit_window_seconds": 604800,
                "reset_at": null
            }
        }
    })
}

fn oauth_plaintext(access: &str, expires_ms: i64, account_id: Option<&str>) -> String {
    let mut credential = json!({
        "type": "oauth",
        "access": access,
        "refresh": "refresh-token-value",
        "expires": expires_ms
    });
    if let Some(account_id) = account_id {
        credential["accountId"] = json!(account_id);
    }
    json!({ "kind": "oauth", "credential": credential }).to_string()
}

fn valid_expiry() -> i64 {
    Utc::now().timestamp_millis() + 3_600_000
}

async fn seed_user(pool: &PgPool, id: &str) {
    sqlx::query(
        r#"INSERT INTO "user" (id, name, email, "emailVerified", "updatedAt")
           VALUES ($1, 'Plan User', $2, true, now())"#,
    )
    .bind(id)
    .bind(format!("{id}@example.test"))
    .execute(pool)
    .await
    .unwrap();
}

/// Seeds one credential row plus its sealed secret
/// (skipped when `plaintext` is `None`: missing secret).
#[allow(clippy::too_many_arguments)]
async fn seed_credential(
    pool: &PgPool,
    credential_id: &str,
    user_id: &str,
    provider: &str,
    label: &str,
    secret_id: &str,
    plaintext: Option<&str>,
    seal_key: &str,
    created_offset_secs: i64,
) {
    if let Some(plaintext) = plaintext {
        let ciphertext = rakazo_auth::secret_seal::seal_secret(seal_key, secret_id, plaintext);
        sqlx::query(
            r#"INSERT INTO secrets (id, "userId", kind, ciphertext)
               VALUES ($1, $2, 'model', $3)"#,
        )
        .bind(secret_id)
        .bind(user_id)
        .bind(ciphertext)
        .execute(pool)
        .await
        .unwrap();
    }
    sqlx::query(
        r#"INSERT INTO user_model_credentials
           (id, "userId", provider, label, "secretId", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, now() + $6 * interval '1 second', now())"#,
    )
    .bind(credential_id)
    .bind(user_id)
    .bind(provider)
    .bind(label)
    .bind(secret_id)
    .bind(created_offset_secs)
    .execute(pool)
    .await
    .unwrap();
}

struct Harness {
    http: Arc<FakeProviderHttp>,
    refreshes: Arc<Mutex<Vec<(String, String)>>>,
    service: BillingPg,
    clock: Arc<Mutex<i64>>,
}

fn harness(pool: PgPool) -> Harness {
    let http = FakeProviderHttp::new();
    let refreshes = Arc::new(Mutex::new(Vec::new()));
    let emu = Arc::new(BillingEmulator::new(BillingEmulatorOptions::default()));
    let provider: Arc<dyn BillingProvider> = emu;
    let recorder = refreshes.clone();
    let clock = Arc::new(Mutex::new(Utc::now().timestamp_millis()));
    let clock_reader = clock.clone();
    let reader = PlanLimitsReader::new(http.clone())
        .with_clock(Arc::new(move || *clock_reader.lock().unwrap()));
    let service = BillingPg::new(pool, Some(provider), "https://app.example".to_owned())
        .with_secret_key(SECRET_KEY.to_owned())
        .with_plan_limits(Arc::new(reader))
        .with_plan_refresher(Arc::new(move |secret_id, provider| {
            recorder.lock().unwrap().push((secret_id, provider));
        }));
    Harness {
        http,
        refreshes,
        service,
        clock,
    }
}

fn app_for(service: &BillingPg, user: &str) -> Router {
    let ctx = ActorContext {
        actor: Actor {
            user_id: Id::new(user).unwrap(),
            space_id: Id::new("space-1").unwrap(),
            email: "plan@example.test".to_owned(),
            is_deployment_owner: false,
        },
        session_id: Some("session_1".to_owned()),
        space_paused: Some(false),
        user_labs: vec![],
        browser_session_cookie: None,
        native_session_id: None,
    };
    merge_guarded(Router::new(), &Some(service.clone())).layer(Extension(ctx))
}

async fn limits(app: &Router, input: Value) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/rpc/usage/limits")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "json": input })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn both_sign_ins_answer_in_creation_order_with_their_tokens() {
    with_database(|pool| async move {
        seed_user(&pool, "user-1").await;
        let codex_secret = oauth_plaintext("codex-access", valid_expiry(), Some("acct-9"));
        let claude_secret = oauth_plaintext("claude-access", valid_expiry(), None);
        // Codex created first, Claude second.
        seed_credential(
            &pool,
            "cred-codex",
            "user-1",
            "openai-codex",
            "My ChatGPT",
            "sec-codex",
            Some(&codex_secret),
            SECRET_KEY,
            -20,
        )
        .await;
        seed_credential(
            &pool,
            "cred-claude",
            "user-1",
            "anthropic",
            "My Claude",
            "sec-claude",
            Some(&claude_secret),
            SECRET_KEY,
            -10,
        )
        .await;

        let h = harness(pool);
        h.http
            .claude
            .lock()
            .unwrap()
            .push_back(Some(claude_body(42.0)));
        h.http
            .chatgpt
            .lock()
            .unwrap()
            .push_back(Some(chatgpt_body(7.0)));
        let app = app_for(&h.service, "user-1");
        let (status, body) = limits(&app, json!({})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let plans = body["json"].as_array().expect("plans array").clone();
        assert_eq!(plans.len(), 2, "{body}");
        assert_eq!(plans[0]["credentialId"], json!("cred-codex"));
        assert_eq!(plans[0]["name"], json!("ChatGPT"));
        assert_eq!(plans[0]["label"], json!("My ChatGPT"));
        assert_eq!(plans[0]["status"], json!("ok"));
        assert!(
            plans[0]["fetchedAt"]
                .as_str()
                .is_some_and(|t| t.ends_with('Z'))
        );
        assert_eq!(plans[0]["windows"][0]["period"], json!("session"));
        assert_eq!(plans[0]["windows"][0]["usedPercent"].as_f64(), Some(7.0));
        assert_eq!(plans[1]["credentialId"], json!("cred-claude"));
        assert_eq!(plans[1]["name"], json!("Claude"));
        assert_eq!(plans[1]["windows"][0]["usedPercent"].as_f64(), Some(42.0));
        assert_eq!(plans[1]["windows"][1]["period"], json!("week"));

        let claude_calls = h.http.calls_to("anthropic");
        assert_eq!(claude_calls.len(), 1);
        assert!(
            claude_calls[0]
                .1
                .iter()
                .any(|(n, v)| n == "authorization" && v == "Bearer claude-access")
        );
        let codex_calls = h.http.calls_to("chatgpt");
        assert_eq!(codex_calls.len(), 1);
        assert!(
            codex_calls[0]
                .1
                .iter()
                .any(|(n, v)| n == "authorization" && v == "Bearer codex-access")
        );
        assert!(
            codex_calls[0]
                .1
                .iter()
                .any(|(n, v)| n == "chatgpt-account-id" && v == "acct-9")
        );
        assert!(h.refreshes.lock().unwrap().is_empty());
        let rendered = body.to_string();
        assert!(
            !rendered.contains("codex-access"),
            "token leaked: {rendered}"
        );
        assert!(
            !rendered.contains("claude-access"),
            "token leaked: {rendered}"
        );
        assert!(
            !rendered.contains("refresh-token-value"),
            "refresh token leaked"
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn api_key_corrupt_unreadable_reconnect_and_missing_secrets_are_left_out() {
    with_database(|pool| async move {
        seed_user(&pool, "user-1").await;
        let good = oauth_plaintext("good-access", valid_expiry(), None);
        // API-key sign-in (bare stored key material).
        seed_credential(
            &pool,
            "cred-apikey",
            "user-1",
            "anthropic",
            "Key",
            "sec-apikey",
            Some("sk-bare-key"),
            SECRET_KEY,
            -50,
        )
        .await;
        // Corrupt JSON object.
        seed_credential(
            &pool,
            "cred-corrupt",
            "user-1",
            "anthropic",
            "Corrupt",
            "sec-corrupt",
            Some("{\"kind\":\"oauth\",\"credential\":{\"type\":\"oauth\"}}"),
            SECRET_KEY,
            -40,
        )
        .await;
        // Sealed under a different key: unreadable here.
        seed_credential(
            &pool,
            "cred-wrongkey",
            "user-1",
            "anthropic",
            "WrongKey",
            "sec-wrongkey",
            Some(&good),
            "another-deployment-key-0123456789ab",
            -30,
        )
        .await;
        // Reconnect-required.
        seed_credential(
            &pool,
            "cred-reconnect",
            "user-1",
            "openai-codex",
            "Reconnect",
            "sec-reconnect",
            Some("{\"kind\":\"oauth\",\"reconnectRequired\":true}"),
            SECRET_KEY,
            -20,
        )
        .await;
        // Secret row missing entirely.
        seed_credential(
            &pool,
            "cred-missing",
            "user-1",
            "anthropic",
            "Missing",
            "sec-missing",
            None,
            SECRET_KEY,
            -10,
        )
        .await;
        // The one good sign-in.
        seed_credential(
            &pool,
            "cred-good",
            "user-1",
            "anthropic",
            "Good",
            "sec-good",
            Some(&good),
            SECRET_KEY,
            0,
        )
        .await;

        let h = harness(pool);
        h.http
            .claude
            .lock()
            .unwrap()
            .push_back(Some(claude_body(10.0)));
        let app = app_for(&h.service, "user-1");
        let (status, body) = limits(&app, json!({ "includeUnavailable": true })).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let plans = body["json"].as_array().expect("plans array").clone();
        assert_eq!(plans.len(), 1, "{body}");
        assert_eq!(plans[0]["credentialId"], json!("cred-good"));
        assert_eq!(h.http.total_calls(), 1);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn expired_token_starts_refresh_and_answers_from_cache() {
    with_database(|pool| async move {
        seed_user(&pool, "user-1").await;
        let good = oauth_plaintext("claude-access", valid_expiry(), None);
        seed_credential(
            &pool,
            "cred-claude",
            "user-1",
            "anthropic",
            "Claude",
            "sec-claude",
            Some(&good),
            SECRET_KEY,
            0,
        )
        .await;

        let h = harness(pool.clone());
        h.http
            .claude
            .lock()
            .unwrap()
            .push_back(Some(claude_body(33.0)));
        let app = app_for(&h.service, "user-1");
        let (status, body) = limits(&app, json!({})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body["json"][0]["windows"][0]["usedPercent"].as_f64(),
            Some(33.0)
        );
        assert_eq!(h.http.total_calls(), 1);

        // The stored token expires: reseal an expired one.
        let expired = oauth_plaintext("claude-access", Utc::now().timestamp_millis() - 1000, None);
        let ciphertext = rakazo_auth::secret_seal::seal_secret(SECRET_KEY, "sec-claude", &expired);
        sqlx::query("UPDATE secrets SET ciphertext = $1 WHERE id = 'sec-claude'")
            .bind(ciphertext)
            .execute(&pool)
            .await
            .unwrap();

        let (status, body) = limits(&app, json!({})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let plans = body["json"].as_array().expect("plans array").clone();
        assert_eq!(plans.len(), 1, "{body}");
        assert_eq!(plans[0]["windows"][0]["usedPercent"].as_f64(), Some(33.0));
        assert_eq!(plans[0]["status"], json!("ok"));
        assert_eq!(
            h.http.total_calls(),
            1,
            "expired token must not call the provider"
        );
        assert_eq!(
            *h.refreshes.lock().unwrap(),
            vec![("sec-claude".to_owned(), "anthropic".to_owned())]
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn expired_token_without_cache_hides_unless_asked() {
    with_database(|pool| async move {
        seed_user(&pool, "user-1").await;
        let expired = oauth_plaintext("claude-access", Utc::now().timestamp_millis() - 1000, None);
        seed_credential(
            &pool,
            "cred-claude",
            "user-1",
            "anthropic",
            "Claude",
            "sec-claude",
            Some(&expired),
            SECRET_KEY,
            0,
        )
        .await;

        let h = harness(pool);
        let app = app_for(&h.service, "user-1");
        let (status, body) = limits(&app, json!({})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"], json!([]));
        let (status, body) = limits(&app, json!({ "includeUnavailable": true })).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let plans = body["json"].as_array().expect("plans array").clone();
        assert_eq!(plans.len(), 1, "{body}");
        assert_eq!(plans[0]["status"], json!("unavailable"));
        assert_eq!(plans[0]["fetchedAt"], Value::Null);
        assert_eq!(plans[0]["windows"], json!([]));
        assert_eq!(h.http.total_calls(), 0);
        assert_eq!(h.refreshes.lock().unwrap().len(), 2);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn refresh_flag_targets_one_sign_in_or_all() {
    with_database(|pool| async move {
        seed_user(&pool, "user-1").await;
        let claude_secret = oauth_plaintext("claude-access", valid_expiry(), None);
        let codex_secret = oauth_plaintext("codex-access", valid_expiry(), Some("acct-1"));
        seed_credential(
            &pool,
            "cred-claude",
            "user-1",
            "anthropic",
            "Claude",
            "sec-claude",
            Some(&claude_secret),
            SECRET_KEY,
            -10,
        )
        .await;
        seed_credential(
            &pool,
            "cred-codex",
            "user-1",
            "openai-codex",
            "ChatGPT",
            "sec-codex",
            Some(&codex_secret),
            SECRET_KEY,
            0,
        )
        .await;

        let h = harness(pool);
        h.http
            .claude
            .lock()
            .unwrap()
            .push_back(Some(claude_body(11.0)));
        h.http
            .chatgpt
            .lock()
            .unwrap()
            .push_back(Some(chatgpt_body(22.0)));
        let app = app_for(&h.service, "user-1");
        let (status, _) = limits(&app, json!({})).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(h.http.calls_to("anthropic").len(), 1);
        assert_eq!(h.http.calls_to("chatgpt").len(), 1);

        *h.clock.lock().unwrap() += 20_000;
        // Targeted refresh: only Claude is re-read.
        h.http
            .claude
            .lock()
            .unwrap()
            .push_back(Some(claude_body(44.0)));
        let (status, body) = limits(
            &app,
            json!({ "refresh": true, "credentialId": "cred-claude" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(h.http.calls_to("anthropic").len(), 2);
        assert_eq!(h.http.calls_to("chatgpt").len(), 1);
        let plans = body["json"].as_array().expect("plans array").clone();
        assert_eq!(plans[0]["windows"][0]["usedPercent"].as_f64(), Some(44.0));
        assert_eq!(plans[1]["windows"][0]["usedPercent"].as_f64(), Some(22.0));

        *h.clock.lock().unwrap() += 20_000;
        // Untargeted refresh re-reads both.
        h.http
            .claude
            .lock()
            .unwrap()
            .push_back(Some(claude_body(55.0)));
        h.http
            .chatgpt
            .lock()
            .unwrap()
            .push_back(Some(chatgpt_body(66.0)));
        let (status, body) = limits(&app, json!({ "refresh": true })).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(h.http.calls_to("anthropic").len(), 3);
        assert_eq!(h.http.calls_to("chatgpt").len(), 2);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn unavailable_readings_hide_unless_asked() {
    with_database(|pool| async move {
        seed_user(&pool, "user-1").await;
        let secret = oauth_plaintext("claude-access", valid_expiry(), None);
        seed_credential(
            &pool,
            "cred-claude",
            "user-1",
            "anthropic",
            "Claude",
            "sec-claude",
            Some(&secret),
            SECRET_KEY,
            0,
        )
        .await;

        let h = harness(pool);
        h.http.claude.lock().unwrap().push_back(None);
        let app = app_for(&h.service, "user-1");
        let (status, body) = limits(&app, json!({})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"], json!([]));
        let (status, body) = limits(&app, json!({ "includeUnavailable": true })).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let plans = body["json"].as_array().expect("plans array").clone();
        assert_eq!(plans.len(), 1, "{body}");
        assert_eq!(plans[0]["status"], json!("unavailable"));
        assert_eq!(plans[0]["fetchedAt"], Value::Null);
        assert_eq!(
            h.http.calls_to("anthropic").len(),
            1,
            "cooldown serves the cache"
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn another_members_sign_ins_are_never_read() {
    with_database(|pool| async move {
        seed_user(&pool, "user-1").await;
        seed_user(&pool, "user-2").await;
        let mine = oauth_plaintext("mine-access", valid_expiry(), None);
        let theirs = oauth_plaintext("theirs-access", valid_expiry(), None);
        seed_credential(
            &pool,
            "cred-mine",
            "user-1",
            "anthropic",
            "Mine",
            "sec-mine",
            Some(&mine),
            SECRET_KEY,
            -10,
        )
        .await;
        seed_credential(
            &pool,
            "cred-theirs",
            "user-2",
            "anthropic",
            "Theirs",
            "sec-theirs",
            Some(&theirs),
            SECRET_KEY,
            0,
        )
        .await;

        let h = harness(pool);
        h.http
            .claude
            .lock()
            .unwrap()
            .push_back(Some(claude_body(5.0)));
        let app = app_for(&h.service, "user-1");
        let (status, body) = limits(&app, json!({})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let plans = body["json"].as_array().expect("plans array").clone();
        assert_eq!(plans.len(), 1, "{body}");
        assert_eq!(plans[0]["credentialId"], json!("cred-mine"));
        for (_, headers) in h.http.calls_to("anthropic") {
            assert!(
                headers
                    .iter()
                    .any(|(n, v)| n == "authorization" && v == "Bearer mine-access")
            );
        }
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn allowlist_leaves_out_providers_without_calls() {
    with_database(|pool| async move {
        seed_user(&pool, "user-1").await;
        let claude_secret = oauth_plaintext("claude-access", valid_expiry(), None);
        let codex_secret = oauth_plaintext("codex-access", valid_expiry(), Some("acct-1"));
        seed_credential(
            &pool,
            "cred-claude",
            "user-1",
            "anthropic",
            "Claude",
            "sec-claude",
            Some(&claude_secret),
            SECRET_KEY,
            -10,
        )
        .await;
        seed_credential(
            &pool,
            "cred-codex",
            "user-1",
            "openai-codex",
            "ChatGPT",
            "sec-codex",
            Some(&codex_secret),
            SECRET_KEY,
            0,
        )
        .await;

        let h = harness(pool);
        h.http
            .chatgpt
            .lock()
            .unwrap()
            .push_back(Some(chatgpt_body(9.0)));
        let app = app_for(&h.service, "user-1");

        unsafe { std::env::set_var("RAKAZO_MODEL_PROVIDER_ALLOWLIST", "openai-codex") };
        let (status, body) = limits(&app, json!({})).await;
        unsafe { std::env::remove_var("RAKAZO_MODEL_PROVIDER_ALLOWLIST") };
        assert_eq!(status, StatusCode::OK, "{body}");
        let plans = body["json"].as_array().expect("plans array").clone();
        assert_eq!(plans.len(), 1, "{body}");
        assert_eq!(plans[0]["credentialId"], json!("cred-codex"));
        assert_eq!(h.http.calls_to("anthropic").len(), 0);
        assert_eq!(h.http.calls_to("chatgpt").len(), 1);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn signed_out_requests_are_refused() {
    with_database(|pool| async move {
        seed_user(&pool, "user-1").await;
        let h = harness(pool);
        // No actor extension on the router at all.
        let app = merge_guarded(Router::new(), &Some(h.service.clone()));
        let (status, _) = limits(&app, json!({})).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    })
    .await;
}
